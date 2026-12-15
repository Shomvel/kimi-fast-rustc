//! A scan may use i + k twice in LIR: for the byte access and for
//! the position returned on a match. Once the address folds into a
//! memory operand, only the exit argument needs the explicit addition.
use super::{AluOp, MBlock, MInst, MemOp, Reg, VReg};

fn candidate(insts: &[MInst], args: &[VReg]) -> Option<(usize, VReg, Reg, i32)> {
    let [
        body @ ..,
        MInst::CmpRR { .. } | MInst::CmpRI { .. },
        MInst::Jcc { .. },
    ] = insts
    else {
        return None;
    };
    for (pos, op) in body.iter().enumerate().rev().take(12) {
        let MInst::AluRI {
            op: AluOp::Add,
            dst: Reg::Virt(dst),
            lhs: base @ Reg::Virt(_),
            imm,
            is_32: false,
        } = *op
        else {
            // Nothing between the old ADD and the branch may observe
            // its flags. The final comparison defines all branch flags.
            if !matches!(
                op,
                MInst::Load { .. }
                    | MInst::LoadSx { .. }
                    | MInst::Mov { .. }
                    | MInst::Mov32 { .. }
                    | MInst::Lea { .. }
                    | MInst::AluRR { .. }
            ) {
                break;
            }
            continue;
        };
        if imm != 0
            && args.contains(&dst)
            && body[pos + 1..].iter().any(|op| {
                matches!(op,MInst::Load{mem,..}|MInst::LoadSx{mem,..}
                if mem.index==Some((base,1)) && mem.disp==imm)
            })
        {
            return Some((pos, dst, base, imm));
        }
    }
    None
}

pub(super) fn sink(blocks: &mut [MBlock], preds: &[Vec<usize>], args: &[Vec<VReg>], count: usize) {
    let mut reads = None;
    for edge in 1..blocks.len() {
        let src = edge - 1;
        if blocks[src].loop_depth == 0
            || blocks[src].is_cold
            || preds[edge] != [src]
            || args[edge].is_empty()
            || !matches!(blocks[edge].insts.as_slice(), [MInst::Jmp { .. }])
        {
            continue;
        }
        let Some((pos, dst, base, disp)) = candidate(&blocks[src].insts, &args[edge]) else {
            continue;
        };
        let uses = reads.get_or_insert_with(|| {
            let mut used = vec![0u8; count];
            let mut visit = |v: VReg| {
                let n = &mut used[v.0 as usize];
                *n = n.saturating_add(1);
            };
            for b in blocks.iter() {
                for op in &b.insts {
                    super::visit_any_vreg_uses(op, &mut visit);
                }
            }
            for &v in args.iter().flatten() {
                visit(v);
            }
            used
        });
        if uses[dst.0 as usize] != 1 {
            continue;
        }
        // Strict SSA makes base stable. LEA preserves flags and has the
        // same wrapping 64-bit result, even if the destination coalesces.
        blocks[src].insts.remove(pos);
        blocks[edge].insts.insert(
            0,
            MInst::Lea {
                dst: Reg::Virt(dst),
                mem: MemOp::base_disp(base, disp),
            },
        );
    }
}

#[test]
fn sink_only_the_single_exit_use_after_folding_the_address() {
    use crate::mir::CondCode;
    let v = |i| Reg::Virt(VReg(i));
    let block = |label, insts| MBlock {
        label,
        insts,
        loop_depth: 1,
        is_cold: false,
        is_diverging: false,
    };
    let original = vec![
        block(
            0,
            vec![
                MInst::AluRI {
                    op: AluOp::Add,
                    dst: v(1),
                    lhs: v(0),
                    imm: 2,
                    is_32: false,
                },
                MInst::Load {
                    dst: v(2),
                    mem: MemOp {
                        base: v(3),
                        index: Some((v(0), 1)),
                        disp: 2,
                    },
                    bytes: 1,
                },
                MInst::CmpRI {
                    lhs: v(2),
                    imm: 0,
                    is_32: true,
                },
                MInst::Jcc {
                    cc: CondCode::Ne,
                    target: 2,
                },
            ],
        ),
        block(1, vec![MInst::Jmp { target: 3 }]),
        block(2, vec![MInst::Jmp { target: 0 }]),
        block(3, vec![MInst::Trap]),
    ];
    for case in 0..=5 {
        let mut blocks = original.clone();
        let mut preds = vec![vec![2], vec![0], vec![0], vec![1]];
        let mut args = vec![vec![], vec![VReg(1)], vec![], vec![]];
        match case {
            1 => args[2].push(VReg(1)),
            2 => preds[1].push(2),
            3 => blocks[0].insts.insert(
                1,
                MInst::SetCc {
                    dst: v(4),
                    cc: CondCode::B,
                },
            ),
            4 => blocks[2].insts.insert(
                0,
                MInst::Mov {
                    dst: v(4),
                    src: v(1),
                },
            ),
            5 => {
                if let MInst::AluRI { is_32, .. } = &mut blocks[0].insts[0] {
                    *is_32 = true
                }
            }
            _ => {}
        }
        sink(&mut blocks, &preds, &args, 5);
        if case == 0 {
            assert!(matches!(blocks[0].insts[0], MInst::Load { .. }));
            assert!(
                matches!(blocks[1].insts[0],MInst::Lea{dst,mem} if dst==v(1)&&mem==MemOp::base_disp(v(0),2))
            );
        } else {
            assert!(
                matches!(blocks[0].insts[0], MInst::AluRI { .. }),
                "case {case}"
            );
            assert_eq!(blocks[1].insts.len(), 1);
        }
    }
}
