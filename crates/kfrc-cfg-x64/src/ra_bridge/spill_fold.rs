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
        } if dead_after
            && matches!(
                op,
                AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
            )
            && ((dst == lhs && rhs == tmp && lhs != tmp)
                || (dst == rhs
                    && lhs == tmp
                    && rhs != tmp
                    && matches!(op, AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor))) =>
        {
            let other = if rhs == tmp { lhs } else { rhs };
            Some(MInst::AluRM {
                op,
                dst,
                lhs: other,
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
            Some(MInst::CmpMI {
                mem,
                imm,
                bytes: if is_32 { 4 } else { 8 },
            })
        }
        MInst::TestRI { lhs, imm, is_32 } if lhs == tmp && dead_after => {
            Some(MInst::TestMI {
                mem,
                imm,
                bytes: if is_32 { 4 } else { 8 },
            })
        }
        _ => None,
    }
}

fn pure_reg_intervening_safe(inst: &MInst, tmp: Reg, mem: MemOp) -> bool {
    if !matches!(
        inst,
        MInst::Mov { .. }
            | MInst::Mov32 { .. }
            | MInst::MovImm { .. }
            | MInst::Movsx { .. }
            | MInst::Lea { .. }
            | MInst::LeaSymbol { .. }
    ) {
        return false;
    }
    let tmp_bit = bit(tmp);
    let mut mem_bits = bit(mem.base);
    if let Some((idx, _)) = mem.index {
        mem_bits |= bit(idx);
    }
    let mut ok = true;
    inst.for_each_def_reg(|r| {
        let b = bit(r);
        if (b & (tmp_bit | mem_bits)) != 0 {
            ok = false;
        }
    });
    inst.for_each_use_reg(|r| {
        if (bit(r) & tmp_bit) != 0 {
            ok = false;
        }
    });
    ok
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
        | MInst::TestMI { .. }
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
    let mut is_reload = vec![false; insts.len()];
    for &j in reloads {
        if j < is_reload.len() {
            is_reload[j] = true;
        }
    }
    let mut removed = vec![false; insts.len()];
    let mut any_removed = false;
    let mut live = u16::MAX;
    for i in (0..insts.len()).rev() {
        let min_j = i.saturating_sub(3);
        for j in (min_j..i).rev() {
            if !is_reload[j] || removed[j] {
                continue;
            }
            let MInst::Load { dst, mem, bytes: 8 } = insts[j] else {
                continue;
            };
            let Some(folded) = consumer(&insts[i], dst, mem, live & bit(dst) == 0) else {
                continue;
            };
            let gap_ok = ((j + 1)..i)
                .all(|k| removed[k] || pure_reg_intervening_safe(&insts[k], dst, mem));
            if gap_ok {
                insts[i] = folded;
                removed[j] = true;
                any_removed = true;
                break;
            }
        }
        if !removed[i] {
            live = before(&insts[i], live);
        }
    }
    if any_removed {
        let mut i = 0;
        insts.retain(|_| {
            let keep = !removed[i];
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

    #[test]
    fn folds_test_ri_commutative_alu_and_across_pure_reg_gap() {
        let tmp = Reg::Phys(PReg::R10);
        let acc = Reg::Phys(PReg::Rax);
        let other = Reg::Phys(PReg::Rcx);
        let mem = MemOp::base_disp(Reg::Phys(PReg::Rsp), 24);
        let reload = MInst::Load {
            dst: tmp,
            mem,
            bytes: 8,
        };
        let ret_rax = MInst::Ret {
            ret_regs: vec![PReg::Rax],
            ret_xmms: vec![],
        };

        // 1. TestRI -> TestMI
        let mut insts = vec![
            reload.clone(),
            MInst::TestRI {
                lhs: tmp,
                imm: 0x1f,
                is_32: true,
            },
            ret_rax.clone(),
        ];
        fold_reloads(&mut insts, &[0]);
        assert!(matches!(
            insts[..],
            [MInst::TestMI { imm: 0x1f, bytes: 4, .. }, MInst::Ret { .. }]
        ));

        // 2. Commutative AluRR (dst == rhs && lhs == tmp) across 1 pure Mov
        let mut insts = vec![
            reload.clone(),
            MInst::MovImm {
                dst: other,
                imm: 7,
            },
            MInst::AluRR {
                op: AluOp::Xor,
                dst: acc,
                lhs: tmp,
                rhs: acc,
                is_32: false,
            },
            ret_rax.clone(),
        ];
        fold_reloads(&mut insts, &[0]);
        assert!(matches!(
            insts[..],
            [
                MInst::MovImm { .. },
                MInst::AluRM { op: AluOp::Xor, bytes: 8, .. },
                MInst::Ret { .. }
            ]
        ));

        // 3. Intervening instruction reading `tmp` MUST block folding!
        let blocked = vec![
            reload.clone(),
            MInst::Mov {
                dst: other,
                src: tmp,
            },
            MInst::AluRR {
                op: AluOp::Add,
                dst: acc,
                lhs: acc,
                rhs: tmp,
                is_32: false,
            },
            ret_rax,
        ];
        let mut insts = blocked.clone();
        fold_reloads(&mut insts, &[0]);
        assert_eq!(insts, blocked);
    }
}
