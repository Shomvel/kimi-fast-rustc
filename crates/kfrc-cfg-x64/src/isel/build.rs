//! Short forms used by instruction selection. Keep the operation width in
//! the constructor name and accept virtual registers before allocation.
use super::{AluOp, CondCode, MInst, MemOp, PReg, Reg, VReg};

impl From<VReg> for Reg {
    fn from(v: VReg) -> Self {
        Self::Virt(v)
    }
}

impl From<PReg> for Reg {
    fn from(r: PReg) -> Self {
        Self::Phys(r)
    }
}

impl MInst {
    pub(crate) fn mov(dst: impl Into<Reg>, src: impl Into<Reg>) -> Self {
        Self::Mov {
            dst: dst.into(),
            src: src.into(),
        }
    }

    pub(crate) fn mov_imm(dst: impl Into<Reg>, imm: i64) -> Self {
        Self::MovImm {
            dst: dst.into(),
            imm,
        }
    }

    pub(crate) fn load(dst: impl Into<Reg>, mem: MemOp, bytes: u8) -> Self {
        Self::Load {
            dst: dst.into(),
            mem,
            bytes,
        }
    }

    pub(crate) fn store(mem: MemOp, src: impl Into<Reg>, bytes: u8) -> Self {
        Self::Store {
            mem,
            src: src.into(),
            bytes,
        }
    }

    pub(crate) fn lea(dst: impl Into<Reg>, mem: MemOp) -> Self {
        Self::Lea {
            dst: dst.into(),
            mem,
        }
    }

    pub(super) fn alu_rr(op: AluOp, dst: VReg, lhs: VReg, rhs: VReg, is_32: bool) -> Self {
        Self::AluRR {
            op,
            dst: dst.into(),
            lhs: lhs.into(),
            rhs: rhs.into(),
            is_32,
        }
    }

    pub(super) fn alu_ri(op: AluOp, dst: VReg, lhs: VReg, imm: i32, is_32: bool) -> Self {
        Self::AluRI {
            op,
            dst: dst.into(),
            lhs: lhs.into(),
            imm,
            is_32,
        }
    }

    pub(super) fn alu64(op: AluOp, dst: VReg, lhs: VReg, rhs: VReg) -> Self {
        Self::alu_rr(op, dst, lhs, rhs, false)
    }

    pub(super) fn alu_imm64(op: AluOp, dst: VReg, lhs: VReg, imm: i32) -> Self {
        Self::alu_ri(op, dst, lhs, imm, false)
    }

    pub(super) fn alu32(op: AluOp, dst: VReg, lhs: VReg, rhs: VReg) -> Self {
        Self::alu_rr(op, dst, lhs, rhs, true)
    }

    pub(super) fn alu_imm32(op: AluOp, dst: VReg, lhs: VReg, imm: i32) -> Self {
        Self::alu_ri(op, dst, lhs, imm, true)
    }

    pub(super) fn cmp64(lhs: VReg, rhs: VReg) -> Self {
        Self::CmpRR {
            lhs: lhs.into(),
            rhs: rhs.into(),
            is_32: false,
        }
    }

    pub(super) fn cmp_imm64(lhs: VReg, imm: i32) -> Self {
        Self::CmpRI {
            lhs: lhs.into(),
            imm,
            is_32: false,
        }
    }

    pub(super) fn setcc(dst: VReg, cc: CondCode) -> Self {
        Self::SetCc {
            dst: dst.into(),
            cc,
        }
    }

    pub(super) fn cmov64(dst: VReg, cc: CondCode, src: VReg, fallback: VReg) -> Self {
        Self::CMov {
            dst: dst.into(),
            cc,
            src: src.into(),
            fallback: fallback.into(),
            is_32: false,
        }
    }

    pub(super) fn cmov32(dst: VReg, cc: CondCode, src: VReg, fallback: VReg) -> Self {
        Self::CMov {
            dst: dst.into(),
            cc,
            src: src.into(),
            fallback: fallback.into(),
            is_32: true,
        }
    }
}
