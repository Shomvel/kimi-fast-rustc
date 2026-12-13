//! Hoist flag-preserving edge copies past a branch when the other successor
//! overwrites their destinations before any read. Fail closed on opaque
//! instructions, implicit uses, live-outs or a second edge into the trampoline.
use crate::mir::{MBlock, MInst, PReg, Reg};
use kfrc_body::fx_hash::HashMap;

fn bit(reg: PReg) -> u16 {
    1 << (reg as u8)
}

fn overwritten(mut dests: u16, block: &MBlock) -> bool {
    for inst in block.insts.iter().take(16) {
        // These instructions have no implicit GPR operands; a 32-bit write
        // also defines the whole physical register. Other cases are unknown.
        match inst {
            MInst::MovImm { .. }
            | MInst::Mov { .. }
            | MInst::Mov32 { .. }
            | MInst::Load { .. }
            | MInst::LoadSx { .. }
            | MInst::Lea { .. }
            | MInst::CmpRI { .. }
            | MInst::CmpRR { .. }
            | MInst::Store { .. } => {}
            _ => return false,
        }
        let mut reads_live = false;
        inst.for_each_use_reg(|r| {
            if let Reg::Phys(p) = r {
                reads_live |= dests & bit(p) != 0;
            }
        });
        if reads_live {
            return false;
        }
        inst.for_each_def_reg(|r| {
            if let Reg::Phys(p) = r {
                dests &= !bit(p);
            }
        });
        if dests == 0 {
            return true;
        }
    }
    false
}

pub(crate) fn run(blocks: &mut [MBlock], frame: Option<PReg>, spill: (i32, i32)) {
    if blocks.len() < 3
        || !blocks
            .iter()
            .any(|b| matches!(b.insts.last(), Some(MInst::Jcc { .. })))
    {
        return;
    }
    let labels: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect();
    let mut npred = vec![0usize; blocks.len()];
    for (i, b) in blocks.iter().enumerate() {
        let mut edge = |t: &u32| {
            if let Some(&j) = labels.get(t) {
                npred[j] += 1;
            }
        };
        for inst in &b.insts {
            match inst {
                MInst::Jmp { target } | MInst::Jcc { target, .. } => edge(target),
                MInst::JumpTable { targets, .. } => targets.iter().for_each(&mut edge),
                _ => {}
            }
        }
        if i + 1 < blocks.len()
            && !b.is_diverging
            && !matches!(
                b.insts.last(),
                Some(
                    MInst::Jmp { .. }
                        | MInst::JumpTable { .. }
                        | MInst::Trap
                        | MInst::Ret { .. }
                        | MInst::TailCallDirect { .. }
                )
            )
        {
            npred[i + 1] += 1;
        }
    }
    for i in 0..blocks.len() - 1 {
        let Some(MInst::Jcc { target, .. }) = blocks[i].insts.last() else {
            continue;
        };
        let taken = labels[target];
        let ft = i + 1;
        if taken == ft {
            continue;
        }
        for (edge, other) in [(taken, ft), (ft, taken)] {
            if edge == 0 || edge == i || npred[edge] != 1 {
                continue;
            }
            let [moves @ .., MInst::Jmp { .. }] = &blocks[edge].insts[..] else {
                continue;
            };
            if !(1..=4).contains(&moves.len()) {
                continue;
            }
            let mut dests = 0;
            let allowed = moves.iter().all(|mi| {
                let dst = match *mi {
                    MInst::Mov { dst, .. }
                    | MInst::Mov32 { dst, .. }
                    | MInst::MovImm { dst, .. } => dst,
                    MInst::Load { dst, mem, bytes: 8 }
                        if matches!(mem.base,Reg::Phys(p) if Some(p)==frame)
                            && mem.index.is_none()
                            && mem.disp >= spill.0
                            && i64::from(mem.disp) + 8 <= i64::from(spill.1) =>
                    {
                        dst
                    }
                    _ => return false,
                };
                let Reg::Phys(p) = dst else {
                    return false;
                };
                if matches!(p, PReg::Rsp | PReg::Rbp) {
                    return false;
                }
                dests |= bit(p);
                true
            });
            if !allowed || !overwritten(dests, &blocks[other]) {
                continue;
            }
            let pos = blocks[i].insts.len() - 1;
            // Preserve x86-64 `cmp/test + jcc` macro-fusion: never splice hoisted
            // copies between a flag-setting comparison and its conditional branch.
            // Place them immediately before the comparison when none of its inputs
            // are written by `moves`; otherwise skip hoisting this edge.
            let insert_pos = if pos >= 1
                && matches!(
                    blocks[i].insts[pos - 1],
                    MInst::CmpRR { .. }
                        | MInst::CmpRI { .. }
                        | MInst::CmpRM { .. }
                        | MInst::CmpMI { .. }
                        | MInst::TestRI { .. }
                        | MInst::TestRM { .. }
                        | MInst::TestMI { .. }
                        | MInst::FloatCmpXmm { .. }
                ) {
                let mut cmp_reads_dest = false;
                blocks[i].insts[pos - 1].for_each_use_reg(|r| {
                    if let Reg::Phys(p) = r {
                        cmp_reads_dest |= dests & bit(p) != 0;
                    }
                });
                if cmp_reads_dest {
                    continue;
                }
                pos - 1
            } else {
                pos
            };
            let n = moves.len();
            let moves = blocks[edge].insts.drain(..n).collect::<Vec<_>>();
            blocks[i].insts.splice(insert_pos..insert_pos, moves);
            break;
        }
    }
}
