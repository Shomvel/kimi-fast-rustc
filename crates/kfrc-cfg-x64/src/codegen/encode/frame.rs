//! Function frame layout analysis (RBP/RSP/dynamic realignment/shrink-wrap/shared epilogue),
//! prologue & epilogue emission, and hot loop-header alignment planning.

use kfrc_body::fx_hash::HashMap;

use crate::mir::{MFunc, MInst, MemOp, PReg, Reg};
use crate::post_ra::shrink_wrap::{
    ShrinkWrapPlan, detect_lightweight_shrink_wrap, remap_shrinkwrap_inst,
};

use super::super::encode_gpr::*;

/// Synthetic internal label for shared multi-byte epilogue deduplication.
pub(super) const SHARED_EPILOGUE_LABEL: u32 = u32::MAX - 1;

pub(super) struct FrameLayout {
    pub uses_wide_vec: bool,
    pub use_vex_128: bool,
    pub emit_vzeroupper: bool,
    pub use_dynamic_realign: bool,
    pub needs_rbp_frame: bool,
    pub has_cs: bool,
    pub rsp_frame_sub: u32,
    pub need_no_rbp_align: bool,
    pub aligned_frame_sub_bytes: u32,
    pub shrink_wrap: Option<ShrinkWrapPlan>,
    pub fast_no_epilogue_bi: Option<usize>,
    pub prologue_at_bi: Option<usize>,
    pub ret_count: usize,
    pub branch_count: usize,
    pub share_epilogue: bool,
    pub max_loop_depth: u16,
    pub block_want_align: Vec<Option<usize>>,
    pub sw_bb0_insts: Option<Vec<MInst>>,
}

impl FrameLayout {
    pub(super) fn analyze(mfunc: &MFunc) -> Self {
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
        && mfunc.calling_conv != kfrc_cfg_ir::ir::CallingConv::ColdPreserveMost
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

    let aligned_frame_sub_bytes = {
        let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
        if (mfunc.total_frame_bytes + pushed_bytes).is_multiple_of(16) {
            mfunc.total_frame_bytes
        } else {
            mfunc.total_frame_bytes + 8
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
                        | MInst::LoadXmm128 { .. } | MInst::LoadXmmInt { .. }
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

        Self {
            uses_wide_vec,
            use_vex_128,
            emit_vzeroupper,
            use_dynamic_realign,
            needs_rbp_frame,
            has_cs,
            rsp_frame_sub,
            need_no_rbp_align,
            aligned_frame_sub_bytes,
            shrink_wrap,
            fast_no_epilogue_bi,
            prologue_at_bi,
            ret_count,
            branch_count,
            share_epilogue,
            max_loop_depth,
            block_want_align,
            sw_bb0_insts,
        }
    }

    pub(super) fn emit_prologue_body(&self, mfunc: &MFunc, bytes: &mut Vec<u8>) {
        if self.use_dynamic_realign {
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
        } else if self.needs_rbp_frame {
            emit_push(bytes, PReg::Rbp);
            emit_mov_rr(bytes, PReg::Rbp, PReg::Rsp);
            // Keep locals next to rbp, and outgoing args below all saved registers.
            let below_saves = if self.has_cs { mfunc.outgoing_stack_bytes } else { 0 };
            let above_saves = self.aligned_frame_sub_bytes - below_saves;
            if above_saves != 0 {
                emit_sub_rsp_imm(bytes, above_saves as i32);
            }
            for &cs in &mfunc.used_callee_saved {
                emit_push(bytes, cs);
            }
            if below_saves != 0 {
                emit_sub_rsp_imm(bytes, below_saves as i32);
            }
        } else {
            if self.has_cs {
                for &cs in &mfunc.used_callee_saved {
                    emit_push(bytes, cs);
                }
            }
            if self.rsp_frame_sub > 0 {
                emit_sub_rsp_imm(bytes, self.rsp_frame_sub as i32);
            } else if self.need_no_rbp_align {
                emit_push(bytes, PReg::Rax);
            }
        }
    }

    pub(super) fn emit_epilogue_body(&self, mfunc: &MFunc, bytes: &mut Vec<u8>, is_tail: bool) {
        if self.use_dynamic_realign {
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
        } else if self.needs_rbp_frame {
            if self.has_cs && mfunc.outgoing_stack_bytes != 0 {
                emit_add_rsp_imm(bytes, mfunc.outgoing_stack_bytes as i32);
            }
            for &cs in mfunc.used_callee_saved.iter().rev() {
                emit_pop(bytes, cs);
            }
            if self.aligned_frame_sub_bytes > 0 {
                // `leave` (`0xC9`, 1 byte: `mov rsp, rbp; pop rbp`) replaces 5-8B `add rsp, imm; pop rbp`!
                bytes.push(0xC9);
            } else {
                emit_pop(bytes, PReg::Rbp);
            }
        } else {
            if self.rsp_frame_sub > 0 {
                emit_add_rsp_imm(bytes, self.rsp_frame_sub as i32);
            } else if self.need_no_rbp_align {
                // 1-byte `pop rcx` on `ret` (never clobbers `rax`/`rdx`); `pop r11` on `tailcall`
                // (never clobbers `rcx` arg3) or `WideMultiRegReturn` (where `rcx` is return reg 2)!
                let use_r11 = is_tail
                    || matches!(
                        mfunc.calling_conv,
                        kfrc_cfg_ir::ir::CallingConv::WideMultiRegReturn { .. }
                    );
                emit_pop(bytes, if use_r11 { PReg::R11 } else { PReg::Rcx });
            }
            if self.has_cs {
                for &cs in mfunc.used_callee_saved.iter().rev() {
                    emit_pop(bytes, cs);
                }
            }
        }
    }
}
