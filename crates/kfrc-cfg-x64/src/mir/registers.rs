//! Register walks shared by liveness, SSA renaming and cold allocation.
//! Match ergonomics bind each field as &T or &mut T according to the caller.
//! Fixed ABI registers are observed separately and are never renamed here.
use super::*;

macro_rules! address_regs {
    ($mem:expr, $f:ident) => {{
        let MemOp { base, index, .. } = $mem;
        $f(base);
        if let Some((idx, _)) = index {
            $f(idx);
        }
    }};
}

macro_rules! gpr_uses {
    ($inst:ident, $f:ident, $iter:ident) => {{
        if let Self::CallIndirect { target, .. } = $inst {
            $f(target);
        }
        match $inst {
            Self::MovImm { .. }
            | Self::SetCc { .. }
            | Self::LeaSymbol { .. }
            | Self::LeaTable { .. }
            | Self::SlotAddr { .. }
            | Self::ZeroXmm { .. }
            | Self::MovFromXmm { .. }
            | Self::MovHiFromXmm { .. }
            | Self::MovXmm { .. }
            | Self::FloatBinOpXmm { .. }
            | Self::FloatCmpXmm { .. }
            | Self::FloatToFloatXmm { .. }
            | Self::FloatToIntXmm { .. }
            | Self::FloatUnaryXmm { .. }
            | Self::Simd128Xmm { .. }
            | Self::ZeroVecWide { .. }
            | Self::MovVecWide { .. }
            | Self::ParallelCopyXmm(_)
            | Self::Jmp { .. }
            | Self::Jcc { .. }
            | Self::Ret { .. }
            | Self::MFence
            | Self::VZeroUpper
            | Self::Trap => {}
            Self::Mov { src, .. }
            | Self::Mov32 { src, .. }
            | Self::Movsx { src, .. }
            | Self::UnaryNeg { src, .. }
            | Self::UnaryNot { src, .. }
            | Self::BitOp { src, .. }
            | Self::Bswap { src, .. }
            | Self::RotateImm { src, .. }
            | Self::MovToXmm { src, .. }
            | Self::MovHiToXmm { src, .. }
            | Self::IntToFloatXmm { src, .. }
            | Self::BroadcastVecWide { src, .. } => $f(src),
            Self::RotateCl { src, cnt, .. } => {
                $f(src);
                $f(cnt);
            }
            Self::AluRR { lhs, rhs, .. }
            | Self::Div { lhs, rhs, .. }
            | Self::DivRem { lhs, rhs, .. }
            | Self::MulHi { lhs, rhs, .. }
            | Self::MulWide { lhs, rhs, .. }
            | Self::AddCarry { lhs, rhs, .. }
            | Self::AluOverflow { lhs, rhs, .. }
            | Self::AdcRR { lhs, rhs, .. }
            | Self::CmpRR { lhs, rhs, .. }
            | Self::Bt { lhs, rhs, .. } => {
                $f(lhs);
                $f(rhs);
            }
            Self::ShrdImm { lo, hi, .. } => {
                $f(lo);
                $f(hi);
            }
            Self::ShrdCl { lo, hi, cnt, .. } => {
                $f(lo);
                $f(hi);
                $f(cnt);
            }
            Self::AluRI { lhs, .. }
            | Self::AddCarryImm { lhs, .. }
            | Self::AdcRI { lhs, .. }
            | Self::CmpRI { lhs, .. }
            | Self::TestRI { lhs, .. } => $f(lhs),
            Self::CMov { src, fallback, .. } => {
                $f(src);
                $f(fallback);
            }
            Self::JumpTable { idx, .. } => $f(idx),
            Self::Load { mem, .. }
            | Self::LoadSx { mem, .. }
            | Self::AtomicLoad { mem, .. }
            | Self::Lea { mem, .. }
            | Self::StoreImm { mem, .. }
            | Self::CmpMI { mem, .. }
            | Self::TestMI { mem, .. }
            | Self::AluMI { mem, .. }
            | Self::LoadFloat { mem, .. }
            | Self::StoreFloat { mem, .. }
            | Self::LoadXmm128 { mem, .. }
            | Self::LoadXmmInt { mem, .. }
            | Self::StoreXmm128 { mem, .. }
            | Self::LoadVecWide { mem, .. }
            | Self::StoreVecWide { mem, .. } => address_regs!(mem, $f),
            Self::CmpRM { reg, mem, .. } | Self::TestRM { reg, mem, .. } => {
                $f(reg);
                address_regs!(mem, $f);
            }
            Self::AluRM { lhs, mem, .. } => {
                $f(lhs);
                address_regs!(mem, $f);
            }
            Self::Store { mem, src, .. }
            | Self::AtomicStore { mem, src, .. }
            | Self::AluMR { mem, src, .. } => {
                address_regs!(mem, $f);
                $f(src);
            }
            Self::SimdWideXmm { rhs_mem, .. } => {
                if let Some(mem) = rhs_mem {
                    address_regs!(mem, $f);
                }
            }
            Self::Vpternlogq512 { src3_mem, .. } => {
                if let Some(mem) = src3_mem {
                    address_regs!(mem, $f);
                }
            }
            Self::CallDirect {
                args, stack_args, ..
            }
            | Self::CallIndirect {
                args, stack_args, ..
            } => {
                for a in args {
                    $f(a);
                }
                for arg in stack_args {
                    match arg {
                        CallStackArg::Gpr { val, .. } => $f(val),
                        CallStackArg::ByVal { src_ptr, .. } => $f(src_ptr),
                        CallStackArg::Vec { .. } => {}
                    }
                }
            }
            Self::TailCallDirect { args, .. } => {
                for a in args {
                    $f(a);
                }
            }
            Self::InlineAsm { inputs, .. } => {
                for (_, r) in inputs {
                    $f(r);
                }
            }
            Self::InlineAsmRendered(asm) => {
                for (_, r) in asm.in_gprs.$iter() {
                    $f(r);
                }
                for x in asm.in_xmms.$iter() {
                    if let MAsmXmmIn::FromGpr { src, .. } = x {
                        $f(src);
                    }
                }
            }
            Self::ParallelCopy(pairs) => {
                for (_, s) in pairs {
                    $f(s);
                }
            }
        }
    }};
}

macro_rules! gpr_defs {
    ($inst:ident, $f:ident) => {{
        match $inst {
            Self::MovImm { dst, .. }
            | Self::SetCc { dst, .. }
            | Self::LeaSymbol { dst, .. }
            | Self::LeaTable { dst, .. }
            | Self::SlotAddr { dst, .. }
            | Self::Mov { dst, .. }
            | Self::Mov32 { dst, .. }
            | Self::Movsx { dst, .. }
            | Self::UnaryNeg { dst, .. }
            | Self::UnaryNot { dst, .. }
            | Self::AluRR { dst, .. }
            | Self::AluRM { dst, .. }
            | Self::Div { dst, .. }
            | Self::MulHi { dst, .. }
            | Self::BitOp { dst, .. }
            | Self::Bswap { dst, .. }
            | Self::RotateImm { dst, .. }
            | Self::RotateCl { dst, .. }
            | Self::ShrdImm { dst, .. }
            | Self::ShrdCl { dst, .. }
            | Self::AdcRR { dst, .. }
            | Self::AddCarryImm { dst, .. }
            | Self::AdcRI { dst, .. }
            | Self::AluRI { dst, .. }
            | Self::CMov { dst, .. }
            | Self::Load { dst, .. }
            | Self::LoadSx { dst, .. }
            | Self::AtomicLoad { dst, .. }
            | Self::Lea { dst, .. }
            | Self::MovFromXmm { dst, .. }
            | Self::MovHiFromXmm { dst, .. }
            | Self::FloatCmpXmm { dst, .. }
            | Self::FloatToIntXmm { dst, .. } => $f(dst),
            Self::IntToFloatXmm { tmp_gpr, .. } => {
                if let Some(t) = tmp_gpr {
                    $f(t);
                }
            }
            Self::JumpTable { tmp, .. } => $f(tmp),
            Self::DivRem { dst_q, dst_r, .. } => {
                $f(dst_q);
                $f(dst_r);
            }
            Self::MulWide { dst_lo, dst_hi, .. } => {
                $f(dst_lo);
                $f(dst_hi);
            }
            Self::AddCarry { dst_lo, carry, .. } => {
                $f(dst_lo);
                if let Some(c) = carry {
                    $f(c);
                }
            }
            Self::AluOverflow { dst, ovf, .. } => {
                $f(dst);
                $f(ovf);
            }
            Self::Simd128Xmm { bitmask_dst, .. } | Self::SimdWideXmm { bitmask_dst, .. } => {
                if let Some(d) = bitmask_dst {
                    $f(d);
                }
            }
            Self::CallDirect {
                ret,
                ret2,
                extra_rets,
                ..
            } => {
                if let Some(r) = ret {
                    $f(r);
                }
                if let Some(r2) = ret2 {
                    $f(r2);
                }
                for (_, r) in extra_rets {
                    $f(r);
                }
            }
            Self::CallIndirect { ret, ret2, .. } => {
                if let Some(r) = ret {
                    $f(r);
                }
                if let Some(r2) = ret2 {
                    $f(r2);
                }
            }
            Self::InlineAsm { outputs, .. } => {
                for (r, _) in outputs {
                    $f(r);
                }
            }
            Self::ParallelCopy(pairs) => {
                for (d, _) in pairs {
                    $f(d);
                }
            }
            Self::Bt { .. }
            | Self::CmpRR { .. }
            | Self::CmpRI { .. }
            | Self::TestRI { .. }
            | Self::CmpRM { .. }
            | Self::TestRM { .. }
            | Self::CmpMI { .. }
            | Self::TestMI { .. }
            | Self::Store { .. }
            | Self::AtomicStore { .. }
            | Self::StoreImm { .. }
            | Self::AluMI { .. }
            | Self::AluMR { .. }
            | Self::TailCallDirect { .. }
            | Self::Jmp { .. }
            | Self::Jcc { .. }
            | Self::Ret { .. }
            | Self::MFence
            | Self::VZeroUpper
            | Self::ZeroXmm { .. }
            | Self::MovToXmm { .. }
            | Self::MovHiToXmm { .. }
            | Self::MovXmm { .. }
            | Self::LoadFloat { .. }
            | Self::StoreFloat { .. }
            | Self::LoadXmm128 { .. }
            | Self::LoadXmmInt { .. }
            | Self::StoreXmm128 { .. }
            | Self::ZeroVecWide { .. }
            | Self::LoadVecWide { .. }
            | Self::BroadcastVecWide { .. }
            | Self::StoreVecWide { .. }
            | Self::MovVecWide { .. }
            | Self::Vpternlogq512 { .. }
            | Self::FloatBinOpXmm { .. }
            | Self::FloatToFloatXmm { .. }
            | Self::FloatUnaryXmm { .. }
            | Self::ParallelCopyXmm(_)
            | Self::InlineAsmRendered(_)
            | Self::Trap => {}
        }
    }};
}

macro_rules! xmm_uses {
    ($inst:ident, $f:ident, $iter:ident) => {{
        match $inst {
            Self::MovHiToXmm { lo, .. } => $f(lo),
            Self::MovFromXmm { xmm, .. }
            | Self::MovHiFromXmm { xmm, .. }
            | Self::StoreXmm128 { xmm, .. } => $f(xmm),
            Self::MovXmm { src, .. }
            | Self::StoreFloat { src, .. }
            | Self::FloatToFloatXmm { src, .. }
            | Self::FloatToIntXmm { src, .. } => $f(src),
            Self::FloatBinOpXmm { lhs, rhs, .. } | Self::FloatCmpXmm { lhs, rhs, .. } => {
                $f(lhs);
                $f(rhs);
            }
            Self::FloatUnaryXmm { lhs, rhs, .. } => {
                $f(lhs);
                if let Some(r) = rhs {
                    $f(r);
                }
            }
            Self::Simd128Xmm {
                op,
                lhs,
                rhs,
                aux_xmm0,
                ..
            } => {
                $f(lhs);
                if !op.is_unary() && !op.is_bitmask() {
                    $f(rhs);
                }
                if let Some(a0) = aux_xmm0 {
                    $f(a0);
                }
            }
            Self::StoreVecWide { reg, .. } => $f(reg),
            Self::MovVecWide { src, .. } => $f(src),
            Self::SimdWideXmm {
                op,
                lhs,
                rhs,
                rhs_mem,
                ..
            } => {
                $f(lhs);
                if !op.is_unary() && !op.is_bitmask() && rhs_mem.is_none() {
                    $f(rhs);
                }
            }
            Self::Vpternlogq512 {
                src1,
                src2,
                src3,
                src3_mem,
                ..
            } => {
                $f(src1);
                $f(src2);
                if src3_mem.is_none() {
                    $f(src3);
                }
            }
            Self::CallDirect {
                xmm_args,
                stack_args,
                ..
            }
            | Self::CallIndirect {
                xmm_args,
                stack_args,
                ..
            } => {
                for (_, x) in xmm_args {
                    $f(x);
                }
                for sa in stack_args {
                    if let CallStackArg::Vec { val, .. } = sa {
                        $f(val);
                    }
                }
            }
            Self::TailCallDirect { xmm_args, .. } => {
                for (_, x) in xmm_args {
                    $f(x);
                }
            }
            Self::ParallelCopyXmm(pairs) => {
                for (_, s) in pairs {
                    $f(s);
                }
            }
            Self::InlineAsmRendered(asm) => {
                for x in asm.in_xmms.$iter() {
                    if let MAsmXmmIn::FromXmm { src, .. } = x {
                        $f(src);
                    }
                }
            }
            _ => {}
        }
    }};
}

macro_rules! xmm_defs {
    ($inst:ident, $f:ident) => {{
        match $inst {
            Self::ZeroXmm { dst }
            | Self::ZeroVecWide { dst, .. }
            | Self::MovXmm { dst, .. }
            | Self::MovVecWide { dst, .. }
            | Self::BroadcastVecWide { dst, .. }
            | Self::LoadFloat { dst, .. }
            | Self::FloatBinOpXmm { dst, .. }
            | Self::FloatToFloatXmm { dst, .. }
            | Self::IntToFloatXmm { dst, .. }
            | Self::FloatUnaryXmm { dst, .. } => $f(dst),
            Self::MovToXmm { xmm, .. }
            | Self::LoadXmm128 { xmm, .. }
            | Self::LoadXmmInt { xmm, .. } => $f(xmm),
            Self::LoadVecWide { reg, .. } => $f(reg),
            Self::MovHiToXmm { dst, tmp, .. } => {
                $f(dst);
                $f(tmp);
            }
            Self::MovHiFromXmm { tmp, .. } => $f(tmp),
            Self::FloatToIntXmm {
                tmp_xmm1, tmp_xmm2, ..
            } => {
                if let Some(t1) = tmp_xmm1 {
                    $f(t1);
                }
                if let Some(t2) = tmp_xmm2 {
                    $f(t2);
                }
            }
            Self::Simd128Xmm {
                op,
                dst,
                tmp1,
                tmp2,
                ..
            } => {
                if !op.is_bitmask() {
                    $f(dst);
                }
                if let Some(t1) = tmp1 {
                    $f(t1);
                }
                if let Some(t2) = tmp2 {
                    $f(t2);
                }
            }
            Self::SimdWideXmm { op, dst, tmp, .. } => {
                if !op.is_bitmask() {
                    $f(dst);
                }
                if let Some(t) = tmp {
                    $f(t);
                }
            }
            Self::Vpternlogq512 { dst, .. } => $f(dst),
            Self::CallDirect { xmm_rets, .. } | Self::CallIndirect { xmm_rets, .. } => {
                for (_, x) in xmm_rets {
                    $f(x);
                }
            }
            Self::ParallelCopyXmm(pairs) => {
                for (d, _) in pairs {
                    $f(d);
                }
            }
            _ => {}
        }
    }};
}

impl MInst {
    /// Visit uses in the GPR bank in operand order.
    pub fn for_each_use_reg(&self, mut f: impl FnMut(Reg)) {
        let mut visit = |reg: &Reg| f(*reg);
        gpr_uses!(self, visit, iter);
    }

    pub(crate) fn for_each_use_reg_mut(&mut self, mut f: impl FnMut(&mut Reg)) {
        gpr_uses!(self, f, iter_mut);
    }

    /// Visit explicit definitions in the GPR bank in operand order.
    pub fn for_each_def_reg(&self, mut f: impl FnMut(Reg)) {
        let mut visit = |reg: &Reg| f(*reg);
        gpr_defs!(self, visit);
    }

    pub(crate) fn for_each_def_reg_mut(&mut self, mut f: impl FnMut(&mut Reg)) {
        gpr_defs!(self, f);
    }

    /// Visit uses in the vector bank in operand order.
    pub fn for_each_use_xmm(&self, mut f: impl FnMut(XmmOperand)) {
        // Return registers are fixed physical uses, not virtual operands.
        if let Self::Ret { ret_xmms, .. } = self {
            for &reg in ret_xmms {
                f(XmmOperand::Phys(reg));
            }
            return;
        }
        let mut visit = |reg: &XmmOperand| f(*reg);
        xmm_uses!(self, visit, iter);
    }

    pub(crate) fn for_each_use_xmm_mut(&mut self, mut f: impl FnMut(&mut XmmOperand)) {
        xmm_uses!(self, f, iter_mut);
    }

    /// Visit explicit definitions in the vector bank in operand order.
    pub fn for_each_def_xmm(&self, mut f: impl FnMut(XmmOperand)) {
        let mut visit = |reg: &XmmOperand| f(*reg);
        xmm_defs!(self, visit);
    }

    pub(crate) fn for_each_def_xmm_mut(&mut self, mut f: impl FnMut(&mut XmmOperand)) {
        xmm_defs!(self, f);
    }
}

#[test]
fn physical_return_registers_are_visible_but_not_renamable() {
    let mut ret = MInst::Ret {
        ret_regs: vec![],
        ret_xmms: vec![XmmReg(0), XmmReg(1)],
    };
    let mut seen = Vec::new();
    ret.for_each_use_xmm(|x| seen.push(x));
    assert_eq!(seen, [XmmOperand::phys(0), XmmOperand::phys(1)]);
    ret.for_each_use_xmm_mut(|_| panic!("cannot rename a fixed return register"));
}

#[test]
fn renaming_respects_operand_order_and_keeps_definitions_separate() {
    let r = |i| Reg::Virt(VReg(i));
    let x = |i| XmmOperand::Virt(VReg(i));
    let store = MInst::Store {
        mem: MemOp {
            base: r(0),
            index: Some((r(1), 4)),
            disp: 8,
        },
        src: r(2),
        bytes: 8,
    };
    let copy = MInst::ParallelCopy(vec![(r(6), r(0)), (r(7), r(1))]);
    let call = MInst::CallIndirect {
        target: r(0),
        args: vec![r(1)],
        stack_args: vec![
            CallStackArg::Gpr {
                val: r(2),
                offset: 0,
            },
            CallStackArg::Vec {
                val: x(5),
                offset: 16,
                bytes: 16,
            },
            CallStackArg::ByVal {
                src_ptr: r(3),
                offset: 32,
                bytes: 24,
            },
        ],
        ret: Some(r(6)),
        ret2: Some(r(7)),
        xmm_args: vec![(0, x(4))],
        xmm_rets: vec![(0, x(8))],
        has_wide_vec_arg: false,
        varargs_al: None,
    };
    for (mut inst, count, defs) in [(store, 3, 0), (copy, 2, 2), (call, 4, 2)] {
        let mut next = 0;
        inst.for_each_use_reg_mut(|reg| {
            assert_eq!(*reg, r(next));
            *reg = r(next + 10);
            next += 1;
        });
        let mut seen = vec![];
        inst.for_each_use_reg(|reg| seen.push(reg));
        inst.for_each_def_reg(|reg| seen.push(reg));
        assert_eq!(
            seen,
            (10..10 + count)
                .chain(6..6 + defs)
                .map(r)
                .collect::<Vec<_>>()
        );
        if matches!(inst, MInst::CallIndirect { .. }) {
            let mut seen = vec![];
            inst.for_each_use_xmm_mut(|v| seen.push(*v));
            inst.for_each_def_xmm(|v| seen.push(v));
            assert_eq!(seen, [x(4), x(5), x(8)]);
        }
    }
}
