//! Reuse a physical register comparison across flag-preserving consumers.
//! Keeping *all* flags identical also preserves uses in successor blocks.
use crate::mir::{MInst, Reg};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rhs {
    Reg(Reg),
    Imm(i32),
}

pub(super) fn run(insts: &mut Vec<MInst>) {
    let mut last = None;
    insts.retain(|i| {
        let cmp = match *i {
            MInst::CmpRR { lhs, rhs, is_32 } => Some((lhs, Rhs::Reg(rhs), is_32)),
            MInst::CmpRI { lhs, imm, is_32 } => Some((lhs, Rhs::Imm(imm), is_32)),
            _ => None,
        };
        if let Some(new) = cmp {
            let keep = last != Some(new);
            last = Some(new);
            return keep;
        }
        if let Some((lhs, rhs, _)) = last {
            // Use an allowlist of actual encoder operations. In particular a
            // MovImm(0) may use XOR, and an ALU op may expand after allocation.
            match *i {
                MInst::CMov { dst, .. }
                | MInst::SetCc { dst, .. }
                | MInst::Mov { dst, .. }
                | MInst::Mov32 { dst, .. }
                | MInst::Movsx { dst, .. }
                | MInst::Lea { dst, .. }
                    if dst != lhs && rhs != Rhs::Reg(dst) =>
                {
                    ()
                }
                _ => last = None,
            }
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::{AluOp, CondCode, PReg};
    #[test]
    fn sharing_ends_on_an_operand_write_or_flag_clobber() {
        let [x, y, z] = [PReg::Rax, PReg::Rbx, PReg::Rcx].map(Reg::Phys);
        let cmp = MInst::CmpRR {
            lhs: x,
            rhs: y,
            is_32: false,
        };
        let cmov = MInst::CMov {
            dst: z,
            src: x,
            fallback: z,
            cc: CondCode::L,
            is_32: false,
        };
        let overwrite = MInst::Mov32 { dst: y, src: z };
        let add = MInst::AluRI {
            op: AluOp::Add,
            dst: z,
            lhs: z,
            imm: 1,
            is_32: false,
        };
        let mut input = vec![
            cmp.clone(),
            cmov.clone(),
            cmp.clone(),
            overwrite.clone(),
            cmp.clone(),
            add.clone(),
            cmp.clone(),
        ];
        run(&mut input);
        assert_eq!(
            input,
            vec![cmp.clone(), cmov, overwrite, cmp.clone(), add, cmp]
        );
    }
}
