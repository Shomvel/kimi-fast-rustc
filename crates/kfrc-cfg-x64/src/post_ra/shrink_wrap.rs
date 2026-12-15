//! Lightweight shrink-wrapping analysis and entry-move remapping for `encode`.

pub(crate) mod diverging;

use kfrc_body::fx_hash::HashMap;
use crate::mir::{AluOp, MFunc, MInst, MemOp, PReg, Reg};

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
        | MInst::Movsx { dst, src, .. }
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
        MInst::AluRI { dst, lhs, .. }
        | MInst::AddCarryImm { dst, lhs, .. }
        | MInst::AdcRI { dst, lhs, .. } => {
            reg_ok(*dst) && reg_ok(*lhs)
        }
        MInst::AluRR { dst, lhs, rhs, .. }
        | MInst::AdcRR { dst, lhs, rhs }
        | MInst::MulHi { dst, lhs, rhs, .. }
        | MInst::ShrdImm { dst, lo: lhs, hi: rhs, .. }
        | MInst::RotateCl { dst, src: lhs, cnt: rhs, .. } => {
            reg_ok(*dst) && reg_ok(*lhs) && reg_ok(*rhs)
        }
        MInst::ShrdCl { dst, lo, hi, cnt } => {
            reg_ok(*dst) && reg_ok(*lo) && reg_ok(*hi) && reg_ok(*cnt)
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
        | MInst::LoadSx { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. } => reg_ok(*dst) && mem_ok(mem),
        MInst::Store { mem, src, .. }
        | MInst::AtomicStore { mem, src, .. }
        | MInst::AluMR { mem, src, .. } => mem_ok(mem) && reg_ok(*src),
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } | MInst::TestMI { mem, .. }
        | MInst::AluMI { mem, .. } => mem_ok(mem),
        MInst::CmpRM { reg, mem, .. } | MInst::TestRM { reg, mem, .. } => reg_ok(*reg) && mem_ok(mem),
        MInst::AluRM { dst, lhs, mem, .. } => reg_ok(*dst) && reg_ok(*lhs) && mem_ok(mem),
        MInst::Jcc { .. } | MInst::Ret { .. } => true,
        MInst::TailCallDirect { args, .. } => args.iter().all(|&r| reg_ok(r)),
        _ => false,
    }
}

pub(crate) struct ShrinkWrapPlan {
    pub(crate) fast_bi: usize,
    pub(crate) prologue_bi: usize,
    /// Prefix `mov arg, cs` instructions hoisted out of `bb0` and sunk right after the
    /// slow-path prologue at `prologue_bi` (with `cs` reads in `bb0` rewritten to `arg`).
    pub(crate) sunk_entry_moves: Vec<(PReg, PReg)>,
}

pub(crate) fn remap_shrinkwrap_inst(inst: &MInst, sunk: &[(PReg, PReg)]) -> MInst {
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
        | MInst::Movsx { dst, src, .. }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. } => {
            *dst = map_r(*dst);
            *src = map_r(*src);
        }
        MInst::AluRI { dst, lhs, .. }
        | MInst::AddCarryImm { dst, lhs, .. }
        | MInst::AdcRI { dst, lhs, .. } => {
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
        MInst::ShrdCl { dst, lo, hi, cnt } => {
            *dst = map_r(*dst);
            *lo = map_r(*lo);
            *hi = map_r(*hi);
            *cnt = map_r(*cnt);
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
        | MInst::LoadSx { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. } => {
            *dst = map_r(*dst);
            *mem = map_m(*mem);
        }
        MInst::MovImm { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. } => {
            *dst = map_r(*dst);
        }
        MInst::MovToXmm { src, .. } | MInst::MovHiToXmm { src, .. } => {
            *src = map_r(*src);
        }
        MInst::Store { mem, src, .. }
        | MInst::AtomicStore { mem, src, .. }
        | MInst::AluMR { mem, src, .. } => {
            *mem = map_m(*mem);
            *src = map_r(*src);
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } | MInst::TestMI { mem, .. }
        | MInst::AluMI { mem, .. } => {
            *mem = map_m(*mem);
        }
        MInst::CmpRM { reg, mem, .. } | MInst::TestRM { reg, mem, .. } => {
            *reg = map_r(*reg);
            *mem = map_m(*mem);
        }
        MInst::AluRM { dst, lhs, mem, .. } => {
            *dst = map_r(*dst);
            *lhs = map_r(*lhs);
            *mem = map_m(*mem);
        }
        MInst::TailCallDirect { args, .. } => {
            for r in args {
                *r = map_r(*r);
            }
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
        | MInst::Movsx { dst, .. }
        | MInst::MovImm { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::LoadSx { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::AluRI { dst, .. } => hit(*dst),
        MInst::AluRR { op, dst, .. } => {
            hit(*dst)
                || (matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar)
                    && (forbidden.contains(&PReg::Rcx) || forbidden.contains(&PReg::R11)))
        }
        MInst::AluRM { dst, .. }
        | MInst::AddCarryImm { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. } => hit(*dst),
        MInst::RotateCl { dst, .. } | MInst::ShrdCl { dst, .. } => {
            hit(*dst) || forbidden.contains(&PReg::Rcx) || forbidden.contains(&PReg::R11)
        }
        MInst::MulHi { dst, .. } => {
            hit(*dst)
                || forbidden.contains(&PReg::Rax)
                || forbidden.contains(&PReg::Rdx)
                || forbidden.contains(&PReg::R11)
        }
        MInst::AddCarry { dst_lo, carry, .. } => hit(*dst_lo) || carry.is_some_and(hit),
        MInst::AluOverflow { dst, ovf, .. } => hit(*dst) || hit(*ovf),
        MInst::CmpRR { .. }
        | MInst::CmpRI { .. }
        | MInst::TestRI { .. }
        | MInst::CmpRM { .. } | MInst::TestRM { .. }
        | MInst::CmpMI { .. } | MInst::TestMI { .. }
        | MInst::Store { .. }
        | MInst::StoreImm { .. }
        | MInst::AluMI { .. }
        | MInst::AluMR { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::TailCallDirect { .. } => false,
        _ => true,
    }
}

/// Detect single-branch entry fast-return shrink-wrapping (including sinking entry `mov arg, cs`
/// copies into the slow-path prologue!).
pub(crate) fn detect_lightweight_shrink_wrap(mfunc: &MFunc) -> Option<ShrinkWrapPlan> {
    if mfunc.max_local_slot_align > 16 {
        return None;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_shift_and_mulhi_clobbers_are_detected() {
        let shl = MInst::AluRR {
            op: AluOp::Shl,
            dst: Reg::Phys(PReg::Rax),
            lhs: Reg::Phys(PReg::Rdi),
            rhs: Reg::Phys(PReg::Rsi),
            is_32: false,
        };
        assert!(inst_writes_any(&shl, &[PReg::Rcx]));
        assert!(inst_writes_any(&shl, &[PReg::R11]));
        assert!(!inst_writes_any(&shl, &[PReg::Rdx]));

        let rot_cl = MInst::RotateCl {
            dst: Reg::Phys(PReg::R8),
            src: Reg::Phys(PReg::R8),
            cnt: Reg::Phys(PReg::Rsi),
            left: true,
            bits: 64,
        };
        assert!(inst_writes_any(&rot_cl, &[PReg::Rcx]));
        assert!(inst_writes_any(&rot_cl, &[PReg::R11]));

        let mulhi = MInst::MulHi {
            dst: Reg::Phys(PReg::R8),
            lhs: Reg::Phys(PReg::Rdi),
            rhs: Reg::Phys(PReg::Rsi),
            signed: false,
        };
        assert!(inst_writes_any(&mulhi, &[PReg::Rax]));
        assert!(inst_writes_any(&mulhi, &[PReg::Rdx]));
        assert!(inst_writes_any(&mulhi, &[PReg::R11]));
    }

    #[test]
    fn remap_shrinkwrap_rewrites_rotate_and_mulhi_operands() {
        let sunk = [(PReg::Rbx, PReg::Rdi), (PReg::R12, PReg::Rsi)];
        let mulhi = MInst::MulHi {
            dst: Reg::Phys(PReg::Rax),
            lhs: Reg::Phys(PReg::Rbx),
            rhs: Reg::Phys(PReg::R12),
            signed: false,
        };
        let remapped = remap_shrinkwrap_inst(&mulhi, &sunk);
        assert_eq!(
            remapped,
            MInst::MulHi {
                dst: Reg::Phys(PReg::Rax),
                lhs: Reg::Phys(PReg::Rdi),
                rhs: Reg::Phys(PReg::Rsi),
                signed: false,
            }
        );
    }
}

