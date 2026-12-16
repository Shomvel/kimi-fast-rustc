//! Function frame layout analysis (RBP/RSP/dynamic realignment/shrink-wrap/shared epilogue),
//! prologue & epilogue emission, and hot loop-header alignment planning.


use crate::mir::{MFunc, MInst, MemOp, PReg, Reg};
use crate::post_ra::shrink_wrap::{
    ShrinkWrapPlan, detect_lightweight_shrink_wrap, diverging, remap_shrinkwrap_inst,
};

use super::super::encode_gpr::*;

/// Synthetic internal label for shared multi-byte epilogue deduplication.
pub(super) const SHARED_EPILOGUE_LABEL: u32 = u32::MAX - 1;

/// Epilogue sharing policy selected per function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EpilogueShareMode {
    /// Every return emits its own inline epilogue + `ret` (zero branch overhead).
    None,
    /// Only cold-block returns jump to a shared epilogue; hot returns stay inline.
    ColdOnly,
    /// All epilogue-bearing returns share one epilogue (used for very large epilogues).
    All,
}

pub(super) struct FrameLayout {
    pub alignment: super::align::Alignment,
    pub use_vex_128: bool,
    pub emit_vzeroupper: bool,
    pub use_dynamic_realign: bool,
    pub needs_rbp_frame: bool,
    pub has_cs: bool,
    pub rsp_frame_sub: u32,
    pub need_no_rbp_align: bool,
    pub aligned_frame_sub_bytes: u32,
    pub shrink_wrap: Option<ShrinkWrapPlan>,
    pub exit_frames: Option<diverging::ExitFrames>,
    pub fast_no_epilogue_bi: Option<usize>,
    pub prologue_at_bi: Option<usize>,
    pub shared_ret_total: usize,
    pub branch_count: usize,
    pub epilogue_share: EpilogueShareMode,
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
                        | MInst::Vpternlogq512 { .. }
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
    let allow_wrap = has_prologue
        && !uses_wide_vec
        && !use_dynamic_realign
        && mfunc.calling_conv != kfrc_cfg_ir::ir::CallingConv::ColdPreserveMost
        && mfunc.blocks.len() >= 2
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("shrink_wrap");
    let exit_frames = if allow_wrap && !kfrc_cfg_ir::PassEnv::get().is_disabled("exit_frames") {
        diverging::detect(mfunc)
    } else {
        None
    };
    let shrink_wrap = if allow_wrap && exit_frames.is_none() {
        detect_lightweight_shrink_wrap(mfunc)
    } else {
        None
    };
    let fast_no_epilogue_bi = shrink_wrap.as_ref().map(|p| p.fast_bi);
    let prologue_at_bi = shrink_wrap.as_ref().map(|p| p.prologue_bi);

    // Epilogue sharing: avoid injecting a taken `jmp SHARED_EPILOGUE` on hot early
    // returns for tiny epilogues; keep hot returns inline unless the epilogue is very
    // large (>= 12B with >= 3 returns), and share epilogues among cold returns.
    let mut ret_count = 0usize;
    let mut cold_ret_count = 0usize;
    let mut branch_count = 0usize;
    let mut alignment = super::align::Alignment::new(mfunc);
    for (bi, block) in mfunc.blocks.iter().enumerate() {
        let in_loop = !block.is_cold && block.loop_depth > 0;
        alignment.has_loop |= in_loop;
        for inst in &block.insts {
            alignment.observe(inst, in_loop);
            if matches!(inst, MInst::Jmp { .. } | MInst::Jcc { .. }) {
                branch_count += 1;
            } else if matches!(inst, MInst::Ret { .. }) && exit_frames.is_none() && Some(bi) != fast_no_epilogue_bi {
                ret_count += 1;
                if block.is_cold {
                    cold_ret_count += 1;
                }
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
    let (epilogue_share, shared_ret_total) =
        if kfrc_cfg_ir::PassEnv::get().is_disabled("hot_inline_epilogue") {
            if epilogue_bytes_est >= 3 && ret_count >= 2 {
                (EpilogueShareMode::All, ret_count)
            } else {
                (EpilogueShareMode::None, 0)
            }
        } else if epilogue_bytes_est >= 12 && ret_count >= 3 {
            (EpilogueShareMode::All, ret_count)
        } else if epilogue_bytes_est >= 4 && cold_ret_count >= 2 {
            (EpilogueShareMode::ColdOnly, cold_ret_count)
        } else {
            (EpilogueShareMode::None, 0)
        };
    if shared_ret_total >= 2 {
        branch_count += shared_ret_total - 1;
    }

    let aligned_frame_sub_bytes = {
        let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
        if (mfunc.total_frame_bytes + pushed_bytes).is_multiple_of(16) {
            mfunc.total_frame_bytes
        } else {
            mfunc.total_frame_bytes + 8
        }
    };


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
            alignment,
            use_vex_128,
            emit_vzeroupper,
            use_dynamic_realign,
            needs_rbp_frame,
            has_cs,
            rsp_frame_sub,
            need_no_rbp_align,
            aligned_frame_sub_bytes,
            shrink_wrap,
            exit_frames,
            fast_no_epilogue_bi,
            prologue_at_bi,
            shared_ret_total,
            branch_count,
            epilogue_share,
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
