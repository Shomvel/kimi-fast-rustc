//! Fuse only adjacent, allocator-origin GPR reloads. The reverse scan requires
//! a definite overwrite before any further read; unknown control flow keeps
//! every register live. No alias analysis or inter-block fixed point is needed.
use super::{AluOp, MInst, MemOp, PReg, Reg};

fn consumer(inst: &MInst, tmp: Reg, mem: MemOp, dead_after: bool) -> Option<MInst> {
    match *inst {
        MInst::AluRR {
            op,
            dst,
            lhs,
            rhs,
            is_32,
        } if dst == lhs
            && rhs == tmp
            && lhs != tmp
            && dead_after
            && matches!(
                op,
                AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
            ) =>
        {
            Some(MInst::AluRM {
                op,
                dst,
                lhs,
                mem,
                bytes: if is_32 { 4 } else { 8 },
            })
        }
        MInst::CmpRR { lhs, rhs, is_32 }
            if dead_after && lhs != rhs && (lhs == tmp || rhs == tmp) =>
        {
            Some(MInst::CmpRM {
                reg: if lhs == tmp { rhs } else { lhs },
                mem,
                mem_is_lhs: lhs == tmp,
                bytes: if is_32 { 4 } else { 8 },
            })
        }
        MInst::CmpRI { lhs, imm, is_32 } if lhs == tmp && dead_after => {
            Some(MInst::CmpMI { mem, imm, bytes: if is_32 { 4 } else { 8 } })
        }
        _ => None,
    }
}

fn bit(r: Reg) -> u16 {
    match r {
        Reg::Phys(p) => 1 << p as u8,
        Reg::Virt(_) => unreachable!("post-RA virtual register"),
    }
}

fn before(inst: &MInst, mut live: u16) -> u16 {
    match inst {
        // Explicit return values plus the frame registers used by the epilogue.
        MInst::Ret { ret_regs, .. } => ret_regs.iter().fold(
            bit(Reg::Phys(PReg::Rsp)) | bit(Reg::Phys(PReg::Rbp)),
            |mask, &p| mask | bit(Reg::Phys(p)),
        ),
        // These have complete, explicit GPR operands. Restrict the transfer
        // to full-register writes; partial writes and implicit operands default
        // to live rather than silently making a temporary dead.
        MInst::MovImm { .. }
        | MInst::Mov { .. }
        | MInst::Mov32 { .. }
        | MInst::Movsx { .. }
        | MInst::Lea { .. }
        | MInst::LeaSymbol { .. }
        | MInst::Load { .. }
        | MInst::LoadSx { .. }
        | MInst::Store { .. }
        | MInst::StoreImm { .. }
        | MInst::CmpRR { .. }
        | MInst::CmpRI { .. }
        | MInst::CmpRM { .. }
        | MInst::CmpMI { .. }
        | MInst::TestRI { .. }
        | MInst::AluRI { .. }
        | MInst::AluRM { .. }
        | MInst::AluRR {
            op: AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor,
            ..
        } => {
            inst.for_each_def_reg(|r| live &= !bit(r));
            inst.for_each_use_reg(|r| live |= bit(r));
            live
        }
        _ => u16::MAX,
    }
}

pub(super) fn fold_reloads(insts: &mut Vec<MInst>, reloads: &[usize]) {
    if reloads.is_empty() {
        return;
    }
    let mut candidates = reloads.iter().rev().copied().peekable();
    let mut removed = Vec::new();
    let mut live = u16::MAX;
    for i in (0..insts.len()).rev() {
        while candidates.peek().is_some_and(|&j| j >= i) {
            candidates.next();
        }
        if let Some(&j) = candidates.peek()
            && j + 1 == i
            && let MInst::Load { dst, mem, bytes: 8 } = insts[j]
            && let Some(folded) = consumer(&insts[i], dst, mem, live & bit(dst) == 0)
        {
            insts[i] = folded;
            removed.push(j);
        }
        if removed.last() != Some(&i) {
            live = before(&insts[i], live);
        }
    }
    if !removed.is_empty() {
        let mut i = 0;
        insts.retain(|_| {
            let keep = removed.last() != Some(&i);
            if !keep {
                removed.pop();
            }
            i += 1;
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_allocator_reloads_with_a_dead_result_can_fold() {
        let tmp = Reg::Phys(PReg::R10);
        let acc = Reg::Phys(PReg::Rax);
        let mem = MemOp::base_disp(Reg::Phys(PReg::Rsp), 16);
        let reload = MInst::Load {
            dst: tmp,
            mem,
            bytes: 8,
        };
        let add = MInst::AluRR {
            op: AluOp::Add,
            dst: acc,
            lhs: acc,
            rhs: tmp,
            is_32: false,
        };
        let ret = |r| MInst::Ret {
            ret_regs: vec![r],
            ret_xmms: vec![],
        };
        let base = vec![reload.clone(), add.clone(), ret(PReg::Rax)];
        let mut insts = base.clone();
        fold_reloads(&mut insts, &[]);
        assert_eq!(insts, base); // Ordinary user load, same address shape.
        fold_reloads(&mut insts, &[0]);
        assert!(matches!(
            insts[..],
            [MInst::AluRM { op: AluOp::Add, .. }, MInst::Ret { .. }]
        ));
        for last in [ret(PReg::R10), MInst::Jmp { target: 1 }] {
            let original = vec![reload.clone(), add.clone(), last];
            let mut insts = original.clone();
            fold_reloads(&mut insts, &[0]);
            assert_eq!(insts, original);
        }
    }
}
