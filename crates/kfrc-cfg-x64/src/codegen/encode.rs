//! Direct x86-64 binary encoder (`MFunc` -> `kfrc_body::EncodedFunction`) and
//! machine-level reference evaluator (`eval_machine`).
//!
//! Emits compact x86-64 machine code directly into byte buffers without going through
//! Cranelift or an external assembler, skipping frame setup entirely for leaf functions
//! with zero stack usage and zero callee-saved registers!

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{CodeRelocation, CodeRelocationKind, EncodedFunction};

pub use crate::eval::eval_machine;
use crate::mir::{AluOp, CondCode, MFunc, MInst, MemOp, PReg, Reg, XmmOperand};
use crate::post_ra::shrink_wrap::{ShrinkWrapPlan, detect_lightweight_shrink_wrap, remap_shrinkwrap_inst};
use super::encode_float::*;
use super::encode_gpr::*;
use super::encode_simd::*;
pub(crate) use super::encode_gpr::phys;

/// Encode a register-allocated `MFunc` directly into x86-64 bytes + ELF relocations.
pub fn encode_x86_64(mfunc: &MFunc) -> EncodedFunction {
    // Encode with exact 2-pass `rel8` short-branch relaxation:
    // Pass 1 assumes every internal `Jmp`/`Jcc` fits in 2 bytes (`EB rel8` / `7x rel8`),
    // widening any jump whose displacement falls outside `[-128, 127]` to `rel32` until fixpoint.
    // Omit the `%rbp` frame pointer completely whenever `total_frame_bytes == 0` and no
    // instruction references `%rbp` (e.g. stack-passed args) — saving 5-13B per zero-frame fn!
    let uses_rbp_mem = mfunc.blocks.iter().any(|b| {
        b.insts.iter().any(|inst| {
            if matches!(
                inst,
                MInst::SlotAddr { .. }
                    | MInst::InlineAsm { .. }
                    | MInst::InlineAsmRendered(_)
            ) {
                return true;
            }
            let mut found = false;
            inst.for_each_mem_op(|mem| {
                if mem.base == Reg::Phys(PReg::Rbp)
                    || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp))
                {
                    found = true;
                }
            });
            found
        })
    });
    let uses_wide_vec = mfunc.ret_is_wide_vec
        || mfunc.vreg_classes.iter().any(|c| {
            matches!(
                c,
                kfrc_cfg_regalloc::RegClass::Vec256 | kfrc_cfg_regalloc::RegClass::Vec512
            )
        })
        || mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| {
                matches!(
                    i,
                    MInst::ZeroVecWide { .. }
                        | MInst::LoadVecWide { .. }
                        | MInst::BroadcastVecWide { .. }
                        | MInst::StoreVecWide { .. }
                        | MInst::MovVecWide { .. }
                        | MInst::SimdWideXmm { .. }
                ) || matches!(
                    i,
                    MInst::InlineAsmRendered(asm)
                        if asm.rendered.contains("ymm") || asm.rendered.contains("zmm")
                )
            })
        });
    let use_vex_128 = uses_wide_vec && mfunc.func_allows_avx;
    let emit_vzeroupper = uses_wide_vec && mfunc.func_allows_avx;
    let use_dynamic_realign = mfunc.max_local_slot_align > 16;
    let needs_rbp_frame =
        use_dynamic_realign || (!mfunc.rbp_as_gpr && (mfunc.total_frame_bytes > 0 || uses_rbp_mem));
    let has_cs = !mfunc.used_callee_saved.is_empty();
    // Wave 2: Fixed-frame RSP addressing (`!needs_rbp_frame && total_frame_bytes > 0`).
    // Entry `rsp` is 8 mod 16; after pushing `cs` regs + `sub rsp, rsp_frame_sub`, `rsp` is 0 mod 16!
    let rsp_frame_sub: u32 = if !needs_rbp_frame && mfunc.total_frame_bytes > 0 {
        let raw = (mfunc.total_frame_bytes + 7) & !7;
        let cs_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
        if (8 + cs_bytes + raw).is_multiple_of(16) {
            raw
        } else {
            raw + 8
        }
    } else {
        0
    };
    // Without `%rbp` and without `rsp_frame_sub`, `rsp` starts 8 mod 16 (return address).
    // Pushing an EVEN number of callee-saved regs leaves `rsp` 8 mod 16 -> need 1 dummy `push rax` (1B) iff `has_calls`.
    // Pushing an ODD number (1, 3, 5) of callee-saved regs ALREADY aligns `rsp` to 16B!
    let need_no_rbp_align = !needs_rbp_frame
        && rsp_frame_sub == 0
        && mfunc.has_calls
        && (mfunc.used_callee_saved.len() % 2 == 0);
    let has_prologue = needs_rbp_frame || has_cs || rsp_frame_sub > 0 || need_no_rbp_align;

    // Stage 3 ①: Lightweight Shrink-Wrapping (`encode.rs`).
    // When `bb0` guards an immediate frame-free fast return (`Ret` or `TailCallDirect`) that
    // touches zero callee-saved regs / `rbp` / `rsp` / calls, defer the prologue into the sole
    // slow-path entry block so fast-path calls execute with 0 `push`/`pop` and 0 stack frame!
    let shrink_wrap: Option<ShrinkWrapPlan> = if has_prologue
        && !uses_wide_vec
        && !use_dynamic_realign
        && mfunc.blocks.len() >= 2
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("shrink_wrap")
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
    let epilogue_bytes_est = mfunc.used_callee_saved.len()
        + usize::from(needs_rbp_frame)
        + usize::from(use_dynamic_realign) * 4
        + usize::from(rsp_frame_sub > 0) * 4
        + usize::from(need_no_rbp_align)
        + usize::from(emit_vzeroupper && !mfunc.ret_is_wide_vec) * 3
        + 1;
    let share_epilogue = epilogue_bytes_est >= 3 && ret_count >= 2;
    if share_epilogue {
        branch_count += ret_count - 1;
    }
    let mut use_long_branch: Vec<bool> = vec![false; branch_count];

    let mut bytes = Vec::with_capacity(mfunc.blocks.len() * 20 + 16);
    let mut relocations = Vec::new();
    let mut label_offsets: HashMap<u32, usize> = HashMap::default();
    let mut fixups: Vec<(usize, u32, usize, bool)> = Vec::new();
    let mut jump_tables: Vec<(usize, Vec<u32>)> = Vec::new();

    let aligned_frame_sub_bytes = {
        let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
        if (mfunc.total_frame_bytes + pushed_bytes).is_multiple_of(16) {
            mfunc.total_frame_bytes
        } else {
            mfunc.total_frame_bytes + 8
        }
    };

    let emit_epilogue_body = |bytes: &mut Vec<u8>, is_tail: bool| {
        if use_dynamic_realign {
            let cs_bytes = (mfunc.used_callee_saved.len() as i32) * 8;
            if cs_bytes == 0 {
                emit_mov_rr(bytes, PReg::Rsp, PReg::Rbp);
            } else {
                emit_mem_op(
                    bytes,
                    true,
                    &[0x8D],
                    PReg::Rsp as u8,
                    MemOp::base_disp(Reg::Phys(PReg::Rbp), -cs_bytes),
                );
            }
            for &cs in mfunc.used_callee_saved.iter().rev() {
                emit_pop(bytes, cs);
            }
            emit_pop(bytes, PReg::Rbp);
        } else if needs_rbp_frame {
            for &cs in mfunc.used_callee_saved.iter().rev() {
                emit_pop(bytes, cs);
            }
            if aligned_frame_sub_bytes > 0 {
                // `leave` (`0xC9`, 1 byte: `mov rsp, rbp; pop rbp`) replaces 5-8B `add rsp, imm; pop rbp`!
                bytes.push(0xC9);
            } else {
                emit_pop(bytes, PReg::Rbp);
            }
        } else {
            if rsp_frame_sub > 0 {
                emit_add_rsp_imm(bytes, rsp_frame_sub as i32);
            } else if need_no_rbp_align {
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

    // Hoist loop-invariant per-block alignment, shrink-wrap remapped bb0, and flag-liveness tables
    // out of the `rel8` branch-relaxation loop!
    let block_want_align: Vec<Option<usize>> = mfunc
        .blocks
        .iter()
        .enumerate()
        .map(|(bi, block)| {
            if !align_loop_header[bi] {
                return None;
            }
            let is_simd_loop = block.insts.iter().any(|i| {
                matches!(
                    i,
                    MInst::Simd128Xmm { .. }
                        | MInst::LoadXmm128 { .. }
                        | MInst::StoreXmm128 { .. }
                        | MInst::SimdWideXmm { .. }
                        | MInst::LoadVecWide { .. }
                        | MInst::BroadcastVecWide { .. }
                )
            });
            Some(
                if is_simd_loop && block.loop_depth == max_loop_depth && block.insts.len() <= 24 {
                    32usize
                } else {
                    16usize
                },
            )
        })
        .collect();

    let sw_bb0_insts: Option<Vec<MInst>> = shrink_wrap.as_ref().and_then(|sw| {
        if sw.sunk_entry_moves.is_empty() || mfunc.blocks.is_empty() {
            return None;
        }
        let skip = sw.sunk_entry_moves.len();
        Some(
            mfunc.blocks[0].insts[skip..]
                .iter()
                .map(|i| remap_shrinkwrap_inst(i, &sw.sunk_entry_moves))
                .collect(),
        )
    });

    // L32 + L45: Compute exact inter-block backward EFLAGS liveness fixpoint across all
    // physical blocks so `MovImm(0)` (`xor`) and `MovImm(-1)` (`or -1`) NEVER clobber
    // live EFLAGS — even when `post_cfg` tail-merges a shared `SetCc`/`CMov`/`Adc`/`Jcc`
    // consumer into a separate successor block!
    let step_flags_live = |inst: &MInst, mut live_f: bool| -> bool {
        // L32: Only clear `live_f` when the encoded instruction is GUARANTEED to overwrite
        // ALL condition flags (CF, ZF, SF, OF, PF). In particular:
        // - `AluRR`/`AluRI` emitted as `lea`, `inc`/`dec` (preserves CF!), `imul`, or shift-by-0 do NOT overwrite all flags.
        // - `RotateImm`/`RotateCl`/`ShrdImm`/`BitOp`/`MulHi`/`MulWide`/`InlineAsm` may preserve some or all flags!
        match *inst {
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
            | MInst::AluRM { .. }
            | MInst::AddCarry { .. }
            | MInst::AluOverflow { .. }
            | MInst::UnaryNeg { .. }
            | MInst::CallDirect { .. }
            | MInst::CallIndirect { .. } => {
                live_f = false;
            }
            MInst::AluRR {
                op, dst, lhs, rhs, ..
            } => {
                let uses_lea = op == AluOp::Add
                    && dst != lhs
                    && dst != rhs
                    && lhs != Reg::Phys(PReg::Rsp)
                    && rhs != Reg::Phys(PReg::Rsp);
                if !uses_lea
                    && matches!(
                        op,
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                    )
                {
                    live_f = false;
                }
            }
            MInst::AluRI {
                op, dst, lhs, imm, ..
            } => {
                let uses_lea = (op == AluOp::Add && dst != lhs && imm != 0)
                    || (op == AluOp::Sub && dst != lhs && imm != i32::MIN && imm != 0);
                let uses_inc_dec =
                    matches!(op, AluOp::Add | AluOp::Sub) && (imm == 1 || imm == -1);
                if !uses_lea
                    && !uses_inc_dec
                    && matches!(
                        op,
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                    )
                {
                    live_f = false;
                }
            }
            _ => {}
        }
        live_f
    };

    let n_mblocks = mfunc.blocks.len();
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(b.label, bi);
    }
    let block_insts_of = |bi: usize| -> &[MInst] {
        if bi == 0
            && let Some(ref sw_insts) = sw_bb0_insts
        {
            sw_insts
        } else {
            &mfunc.blocks[bi].insts
        }
    };
    let mut phys_succs: Vec<Vec<usize>> = Vec::with_capacity(n_mblocks);
    for bi in 0..n_mblocks {
        let insts = block_insts_of(bi);
        let mut s = Vec::new();
        match insts.last() {
            Some(MInst::Jmp { target }) => {
                if let Some(&ti) = lbl_to_bi.get(target) {
                    s.push(ti);
                }
            }
            Some(MInst::Jcc { target, .. }) => {
                if let Some(&ti) = lbl_to_bi.get(target) {
                    s.push(ti);
                }
                if bi + 1 < n_mblocks {
                    s.push(bi + 1);
                }
            }
            Some(MInst::JumpTable { targets, .. }) => {
                for t in targets {
                    if let Some(&ti) = lbl_to_bi.get(t) {
                        s.push(ti);
                    }
                }
            }
            Some(MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. }) => {}
            _ => {
                if bi + 1 < n_mblocks {
                    s.push(bi + 1);
                }
            }
        }
        phys_succs.push(s);
    }
    let mut flags_live_in = vec![false; n_mblocks];
    let mut flags_live_out = vec![false; n_mblocks];
    let mut flags_changed = true;
    while flags_changed {
        flags_changed = false;
        for bi in (0..n_mblocks).rev() {
            let out_f = phys_succs[bi].iter().any(|&s| flags_live_in[s]);
            let mut cur_f = out_f;
            for inst in block_insts_of(bi).iter().rev() {
                cur_f = step_flags_live(inst, cur_f);
            }
            if cur_f != flags_live_in[bi] || out_f != flags_live_out[bi] {
                flags_live_in[bi] = cur_f;
                flags_live_out[bi] = out_f;
                flags_changed = true;
            }
        }
    }

    let block_flags_live: Vec<Vec<bool>> = (0..n_mblocks)
        .map(|bi| {
            let block_insts = block_insts_of(bi);
            let n_insts = block_insts.len();
            let mut flags_live = vec![false; n_insts];
            let mut live_f = flags_live_out[bi];
            for i in (0..n_insts).rev() {
                flags_live[i] = live_f;
                live_f = step_flags_live(&block_insts[i], live_f);
            }
            flags_live
        })
        .collect();

    loop {
        bytes.clear();
        relocations.clear();
        label_offsets.clear();
        fixups.clear();
        jump_tables.clear();
        let mut branch_idx = 0usize;
        let mut rets_seen = 0usize;

        let emit_prologue_body = |bytes: &mut Vec<u8>| {
            if use_dynamic_realign {
                emit_push(bytes, PReg::Rbp);
                emit_mov_rr(bytes, PReg::Rbp, PReg::Rsp);
                for &cs in &mfunc.used_callee_saved {
                    emit_push(bytes, cs);
                }
                emit_alu_ri_w(
                    bytes,
                    true,
                    4,
                    PReg::Rsp,
                    -(mfunc.max_local_slot_align as i32),
                );
                if mfunc.total_frame_bytes > 0 {
                    emit_sub_rsp_imm(bytes, mfunc.total_frame_bytes as i32);
                }
            } else if needs_rbp_frame {
                emit_push(bytes, PReg::Rbp);
                emit_mov_rr(bytes, PReg::Rbp, PReg::Rsp);
                if aligned_frame_sub_bytes > 0 {
                    emit_sub_rsp_imm(bytes, aligned_frame_sub_bytes as i32);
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
                if rsp_frame_sub > 0 {
                    emit_sub_rsp_imm(bytes, rsp_frame_sub as i32);
                } else if need_no_rbp_align {
                    emit_push(bytes, PReg::Rax);
                }
            }
        };

        // --- Compact Prologue (0B leaf, 1B `push cs`/`push rax`, full RBP only when needed!) ---
        if prologue_at_bi.is_none() {
            emit_prologue_body(&mut bytes);
        }

        for (bi, block) in mfunc.blocks.iter().enumerate() {
            if let Some(want_align) = block_want_align[bi] {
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
            let block_insts: &[MInst] = if bi == 0
                && let Some(ref sw_insts) = sw_bb0_insts
            {
                sw_insts
            } else {
                &block.insts
            };
            let flags_live = &block_flags_live[bi];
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
                        // L31: When `d` is `r12` or `rsp` (`(d & 7) == 4`), ModRM rm=4 requires SIB `0x24`!
                        if ((d as u8) & 7) == 4 {
                            bytes.push(0x24);
                        }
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
                MInst::CallDirect {
                    symbol,
                    has_wide_vec_arg,
                    ..
                } => {
                    if emit_vzeroupper && !*has_wide_vec_arg {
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
                MInst::TailCallDirect {
                    symbol,
                    has_wide_vec_arg,
                    ..
                } => {
                    if emit_vzeroupper && !*has_wide_vec_arg {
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
                MInst::CallIndirect {
                    target,
                    has_wide_vec_arg,
                    ..
                } => {
                    if emit_vzeroupper && !*has_wide_vec_arg {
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
                        if emit_vzeroupper && !mfunc.ret_is_wide_vec {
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
                MInst::ZeroXmm { dst } => {
                    emit_zero_xmm(&mut bytes, use_vex_128, dst.to_phys().0);
                }
                MInst::MovToXmm { xmm, src, is_f32 } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        emit_vex_rr(&mut bytes, 1, 1, u8::from(!*is_f32), 0, 0x6E, x, 0, phys(*src) as u8);
                    } else {
                        emit_mov_xmm_from_gpr(&mut bytes, x, phys(*src), *is_f32);
                    }
                }
                MInst::MovHiToXmm { dst, lo, src, tmp } => {
                    let d = dst.to_phys().0;
                    let l = lo.to_phys().0;
                    let t = tmp.to_phys().0;
                    debug_assert!(t != l && t != d, "MovHiToXmm tmp must be EarlyDef distinct from lo/dst");
                    if use_vex_128 {
                        emit_vex_rr(&mut bytes, 1, 1, 1, 0, 0x6E, t, 0, phys(*src) as u8);
                        emit_vex_rr(&mut bytes, 1, 1, 0, 0, 0x6C, d, l, t);
                    } else {
                        emit_movdqa_rr(&mut bytes, false, d, l);
                        emit_mov_xmm_from_gpr(&mut bytes, t, phys(*src), false);
                        emit_punpcklqdq(&mut bytes, d, t);
                    }
                }
                MInst::MovFromXmm { dst, xmm, is_f32 } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        emit_vex_rr(&mut bytes, 1, 1, u8::from(!*is_f32), 0, 0x7E, x, 0, phys(*dst) as u8);
                    } else {
                        emit_mov_gpr_from_xmm(&mut bytes, phys(*dst), x, *is_f32);
                    }
                }
                MInst::MovHiFromXmm { dst, xmm, tmp } => {
                    let x = xmm.to_phys().0;
                    let t = tmp.to_phys().0;
                    if use_vex_128 {
                        // VEX.128.66.0F.WIG 70 /r ib: vpshufd t, x, 0xEE; vmovq dst, t
                        emit_vex_rr(&mut bytes, 1, 1, 0, 0, 0x70, t, 0, x);
                        bytes.push(0xEE);
                        emit_vex_rr(&mut bytes, 1, 1, 1, 0, 0x7E, t, 0, phys(*dst) as u8);
                    } else {
                        emit_sse_rr(&mut bytes, 0x66, &[0x0F, 0x70], t, x);
                        bytes.push(0xEE);
                        emit_mov_gpr_from_xmm(&mut bytes, phys(*dst), t, false);
                    }
                }
                MInst::MovXmm { dst, src } => {
                    emit_movdqa_rr(&mut bytes, use_vex_128, dst.to_phys().0, src.to_phys().0);
                }
                MInst::LoadFloat { dst, mem, is_f32 } => {
                    let x = match *dst {
                        XmmOperand::Phys(r) => r.0,
                        XmmOperand::Virt(v) => {
                            panic!("unallocated virtual XMM register {v:?} reached x86-64 encoder")
                        }
                    };
                    if use_vex_128 {
                        emit_vex_mem(
                            &mut bytes,
                            1,
                            if *is_f32 { 2 } else { 3 },
                            0,
                            0,
                            0x10,
                            x,
                            0,
                            *mem,
                        );
                    } else {
                        bytes.push(if *is_f32 { 0xF3 } else { 0xF2 });
                        emit_mem_op(&mut bytes, false, &[0x0F, 0x10], x, *mem);
                    }
                }
                MInst::StoreFloat { src, mem, is_f32 } => {
                    let x = match *src {
                        XmmOperand::Phys(r) => r.0,
                        XmmOperand::Virt(v) => {
                            panic!("unallocated virtual XMM register {v:?} reached x86-64 encoder")
                        }
                    };
                    if use_vex_128 {
                        emit_vex_mem(
                            &mut bytes,
                            1,
                            if *is_f32 { 2 } else { 3 },
                            0,
                            0,
                            0x11,
                            x,
                            0,
                            *mem,
                        );
                    } else {
                        bytes.push(if *is_f32 { 0xF3 } else { 0xF2 });
                        emit_mem_op(&mut bytes, false, &[0x0F, 0x11], x, *mem);
                    }
                }
                MInst::LoadXmm128 { xmm, mem } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        // VEX.128.F3.0F.WIG 6F /r: vmovdqu xmm, [mem] (avoids 70-cycle AVX-SSE stall!)
                        emit_vex_mem(&mut bytes, 1, 2, 0, 0, 0x6F, x, 0, *mem);
                    } else {
                        bytes.push(0xF3);
                        emit_mem_op(&mut bytes, false, &[0x0F, 0x6F], x, *mem);
                    }
                }
                MInst::StoreXmm128 { mem, xmm } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        // VEX.128.F3.0F.WIG 7F /r: vmovdqu [mem], xmm (avoids 70-cycle AVX-SSE stall!)
                        emit_vex_mem(&mut bytes, 1, 2, 0, 0, 0x7F, x, 0, *mem);
                    } else {
                        bytes.push(0xF3);
                        emit_mem_op(&mut bytes, false, &[0x0F, 0x7F], x, *mem);
                    }
                }
                MInst::ZeroVecWide { dst, is_512: _ } => {
                    // VEX.128.66.0F.WIG EF /r: `vpxor xmm_d, xmm_d, xmm_d` architecturally zeroes
                    // all 256/512 bits of `ymm_d`/`zmm_d` (`d < 16`) with 0-latency rename!
                    let d = dst.to_phys().0;
                    emit_vex_rr(&mut bytes, 1, 1, 0, 0, 0xEF, d, d, d);
                }
                MInst::BroadcastVecWide {
                    dst,
                    src,
                    elem_bytes,
                    is_512,
                } => {
                    let d = dst.to_phys().0;
                    // VEX.128.66.0F.W0/W1 6E /r: `vmovd`/`vmovq xmm_d, src`
                    let w = u8::from(*elem_bytes == 8);
                    emit_vex_rr(&mut bytes, 1, 1, w, 0, 0x6E, d, 0, phys(*src) as u8);
                    let opcode = match *elem_bytes {
                        1 => 0x78u8, // vpbroadcastb
                        2 => 0x79u8, // vpbroadcastw
                        4 => 0x58u8, // vpbroadcastd
                        8 => 0x59u8, // vpbroadcastq
                        other => panic!("unsupported BroadcastVecWide elem_bytes {other}"),
                    };
                    if *is_512 {
                        emit_evex512_rr(&mut bytes, 2, 1, 0, opcode, d, 0, d);
                    } else {
                        emit_vex_rr(&mut bytes, 2, 1, 0, 1, opcode, d, 0, d);
                    }
                }
                MInst::LoadVecWide { reg, mem, is_512 } => {
                    let r = reg.to_phys().0;
                    if *is_512 {
                        // EVEX.512.F3.0F.W1 6F /r: vmovdqu64 zmm, [mem]
                        emit_evex512_mem(&mut bytes, 1, 2, 1, 0x6F, r, 0, *mem);
                    } else {
                        // VEX.256.F3.0F.WIG 6F /r: vmovdqu ymm, [mem]
                        emit_vex_mem(&mut bytes, 1, 2, 0, 1, 0x6F, r, 0, *mem);
                    }
                }
                MInst::StoreVecWide { mem, reg, is_512 } => {
                    let r = reg.to_phys().0;
                    if *is_512 {
                        // EVEX.512.F3.0F.W1 7F /r: vmovdqu64 [mem], zmm
                        emit_evex512_mem(&mut bytes, 1, 2, 1, 0x7F, r, 0, *mem);
                    } else {
                        // VEX.256.F3.0F.WIG 7F /r: vmovdqu [mem], ymm
                        emit_vex_mem(&mut bytes, 1, 2, 0, 1, 0x7F, r, 0, *mem);
                    }
                }
                MInst::MovVecWide { dst, src, is_512 } => {
                    let d = dst.to_phys().0;
                    let s = src.to_phys().0;
                    if d != s {
                        if *is_512 {
                            // EVEX.512.66.0F.W1 6F /r: vmovdqa64 zmm, zmm
                            emit_evex512_rr(&mut bytes, 1, 1, 1, 0x6F, d, 0, s);
                        } else {
                            // VEX.256.66.0F.WIG 6F /r: vmovdqa ymm, ymm
                            emit_vex_rr(&mut bytes, 1, 1, 0, 1, 0x6F, d, 0, s);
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
                    tmp,
                } => {
                    emit_simd_wide_xmm(
                        &mut bytes,
                        *op,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                        *rhs_mem,
                        *is_512,
                        bitmask_dst.map(phys),
                        tmp.map(|t| t.to_phys().0),
                    );
                }
                MInst::FloatBinOpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_binop_xmm(
                        &mut bytes,
                        use_vex_128,
                        *op,
                        *is_f32,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                    );
                }
                MInst::FloatCmpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_cmp_xmm(
                        &mut bytes,
                        use_vex_128,
                        *op,
                        *is_f32,
                        phys(*dst),
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                    );
                }
                MInst::FloatToFloatXmm {
                    src_is_f32,
                    dst_is_f32,
                    dst,
                    src,
                } => {
                    emit_float_to_float_xmm(
                        &mut bytes,
                        use_vex_128,
                        *src_is_f32,
                        *dst_is_f32,
                        dst.to_phys().0,
                        src.to_phys().0,
                    );
                }
                MInst::IntToFloatXmm {
                    src_bits,
                    src_signed,
                    dst_is_f32,
                    dst,
                    src,
                    tmp_gpr,
                } => {
                    emit_int_to_float_xmm(
                        &mut bytes,
                        use_vex_128,
                        *src_bits,
                        *src_signed,
                        *dst_is_f32,
                        dst.to_phys().0,
                        phys(*src),
                        tmp_gpr.map(phys),
                    );
                }
                MInst::FloatToIntXmm {
                    src_is_f32,
                    dst_bits,
                    dst_signed,
                    dst,
                    src,
                    tmp_xmm1,
                    tmp_xmm2,
                } => {
                    emit_float_to_int_xmm(
                        &mut bytes,
                        use_vex_128,
                        *src_is_f32,
                        *dst_bits,
                        *dst_signed,
                        phys(*dst),
                        src.to_phys().0,
                        tmp_xmm1.map(|x| x.to_phys().0),
                        tmp_xmm2.map(|x| x.to_phys().0),
                    );
                }
                MInst::FloatUnaryXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_unary_xmm(
                        &mut bytes,
                        use_vex_128,
                        *op,
                        *is_f32,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.map(|x| x.to_phys().0),
                    );
                }
                MInst::Simd128Xmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    bitmask_dst,
                    tmp1,
                    tmp2,
                    ..
                } => {
                    emit_simd128_xmm(
                        &mut bytes,
                        use_vex_128,
                        *op,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                        bitmask_dst.map(phys),
                        tmp1.map(|x| x.to_phys().0),
                        tmp2.map(|x| x.to_phys().0),
                    );
                }
                MInst::ParallelCopyXmm(_) => {
                    unreachable!("ParallelCopyXmm must be eliminated during SSA construction")
                }
                MInst::InlineAsm {
                    code,
                    relocs,
                    align,
                    ..
                } => {
                    if *align >= 2 {
                        let a = *align as usize;
                        let rem = bytes.len() % a;
                        if rem != 0 {
                            emit_nop_padding(&mut bytes, a - rem);
                        }
                    }
                    let base_off = bytes.len();
                    bytes.extend_from_slice(code);
                    for (ro, rk, sym, addend) in relocs {
                        relocations.push(CodeRelocation {
                            offset: (base_off + *ro as usize) as u64,
                            target: sym.clone(),
                            kind: *rk,
                            addend: *addend,
                        });
                    }
                }
                MInst::InlineAsmRendered(asm) => {
                    let base_off = bytes.len() as u64;
                    let (asm_bytes, asm_relocs) =
                        crate::inline_asm_encode::encode_inline_asm(&asm.rendered, asm.att_syntax);
                    bytes.extend_from_slice(&asm_bytes);
                    for mut r in asm_relocs {
                        r.offset += base_off;
                        relocations.push(r);
                    }
                }
                MInst::Trap => {
                    bytes.extend_from_slice(&[0x0F, 0x0B]); // ud2
                }
                MInst::ParallelCopy(_) | MInst::SlotAddr { .. } => {}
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

    let has_simd128 = mfunc.blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i,
                MInst::Simd128Xmm { .. } | MInst::LoadXmm128 { .. } | MInst::StoreXmm128 { .. }
            )
        })
    });
    let align = if mfunc.blocks.first().is_some_and(|b| b.is_cold) {
        1
    } else if max_loop_depth > 0 || uses_wide_vec || has_simd128 {
        fn_align()
    } else if bytes.len() <= 32 {
        4
    } else {
        fn_align().min(16)
    };
    EncodedFunction {
        symbol: mfunc.symbol.clone(),
        bytes,
        align,
        relocations,
    }
}

/// Configurable universal function alignment (from `PassEnv::fn_align`, default `32`).
#[inline]
fn fn_align() -> u64 {
    kfrc_cfg_ir::PassEnv::get().fn_align
}

