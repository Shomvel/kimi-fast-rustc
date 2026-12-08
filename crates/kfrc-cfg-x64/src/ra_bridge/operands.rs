use super::*;


/// Push operands of `inst` to `ra.operands` in the EXACT order that `apply_inst_allocs` reads.
/// Returns `(flags, clobber_id)`.
pub(super) fn push_inst_operands(
    inst: &MInst,
    ra: &mut RaFunc,
    call_clobber_id: u16,
    div_clobber_id: u16,
    is_final_diverging_call: bool,
    rsp_frame_candidate: bool,
) -> (u8, u16) {
    macro_rules! def {
        ($r:expr) => {
            ra.operands.push(Operand::new(to_wreg($r), OperandKind::Def))
        };
    }
    macro_rules! early_def {
        ($r:expr) => {
            ra.operands
                .push(Operand::new(to_wreg($r), OperandKind::EarlyDef))
        };
    }
    macro_rules! use_r {
        ($r:expr) => {
            ra.operands.push(Operand::new(to_wreg($r), OperandKind::Use))
        };
    }
    macro_rules! use_mem {
        ($mem:expr) => {{
            let base_reg = if rsp_frame_candidate
                && $mem.base == Reg::Phys(PReg::Rbp)
                && $mem.disp < 0
            {
                Reg::Phys(PReg::Rsp)
            } else {
                $mem.base
            };
            use_r!(base_reg);
            if let Some((idx, _)) = $mem.index {
                use_r!(idx);
            }
        }};
    }

    match inst {
        MInst::Mov { dst, src } => {
            def!(*dst);
            use_r!(*src);
            (INST_IS_MOVE, NO_CLOBBER)
        }
        MInst::Mov32 { dst, src }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. }
        | MInst::FloatCastXmm { dst, src, .. } => {
            def!(*dst);
            use_r!(*src);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::RotateCl { dst, src, cnt, .. } => {
            def!(*dst);
            use_r!(*src);
            use_r!(*cnt);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::AluRR {
            op, dst, lhs, rhs, ..
        } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            let comm = matches!(
                op,
                AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor | AluOp::Imul
            );
            let flags = if comm {
                INST_REUSE_HINT | INST_REUSE_COMMUTES
            } else {
                INST_REUSE_HINT
            };
            (flags, NO_CLOBBER)
        }
        MInst::AluRI { dst, lhs, .. } | MInst::AdcRI { dst, lhs, .. } => {
            def!(*dst);
            use_r!(*lhs);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::AdcRR { dst, lhs, rhs } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
        }
        MInst::ShrdImm { dst, lo, hi, .. } => {
            def!(*dst);
            use_r!(*lo);
            use_r!(*hi);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::AddCarry {
            dst_lo,
            carry,
            lhs,
            rhs,
        } => {
            def!(*dst_lo);
            use_r!(*lhs);
            use_r!(*rhs);
            if let Some(c) = carry {
                def!(*c);
            }
            (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
        }
        MInst::AluOverflow {
            is_sub,
            dst,
            ovf,
            lhs,
            rhs,
            ..
        } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            def!(*ovf);
            let flags = if *is_sub {
                INST_REUSE_HINT
            } else {
                INST_REUSE_HINT | INST_REUSE_COMMUTES
            };
            (flags, NO_CLOBBER)
        }
        MInst::CMov {
            dst,
            src,
            fallback,
            ..
        } => {
            def!(*dst);
            use_r!(*fallback);
            use_r!(*src);
            (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
        }
        MInst::Div { dst, lhs, rhs, .. } | MInst::MulHi { dst, lhs, rhs, .. } => {
            def!(*dst);
            use_r!(*lhs);
            use_r!(*rhs);
            (0, div_clobber_id)
        }
        MInst::MulWide {
            dst_lo,
            dst_hi,
            lhs,
            rhs,
            ..
        } => {
            def!(*dst_lo);
            def!(*dst_hi);
            use_r!(*lhs);
            use_r!(*rhs);
            (0, div_clobber_id)
        }
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. } => {
            def!(*dst);
            (0, NO_CLOBBER)
        }
        MInst::Load { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            def!(*dst);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            use_mem!(mem);
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => {
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::CmpRR { lhs, rhs, .. } => {
            use_r!(*lhs);
            use_r!(*rhs);
            (0, NO_CLOBBER)
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            use_r!(*lhs);
            (0, NO_CLOBBER)
        }
        MInst::CmpRM { reg, mem, .. } => {
            use_r!(*reg);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => {
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::Simd128Xmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                def!(*d);
            }
            (0, NO_CLOBBER)
        }
        MInst::SimdWideXmm {
            rhs_mem,
            bitmask_dst,
            ..
        } => {
            if let Some(d) = bitmask_dst {
                def!(*d);
            }
            if let Some(mem) = rhs_mem {
                use_mem!(mem);
            }
            (0, NO_CLOBBER)
        }
        MInst::JumpTable { idx, tmp, .. } => {
            early_def!(*tmp);
            use_r!(*idx);
            (0, NO_CLOBBER)
        }
        MInst::CallDirect {
            args,
            ret,
            ret2,
            varargs_al,
            ..
        } => {
            for &a in args {
                use_r!(a);
            }
            if varargs_al.is_some() {
                use_r!(Reg::Phys(PReg::Rax));
            }
            if let Some(r) = ret {
                def!(*r);
            }
            if let Some(r2) = ret2 {
                def!(*r2);
            }
            (
                0,
                if is_final_diverging_call {
                    NO_CLOBBER
                } else {
                    call_clobber_id
                },
            )
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
            varargs_al,
            ..
        } => {
            use_r!(*target);
            for &a in args {
                use_r!(a);
            }
            if varargs_al.is_some() {
                use_r!(Reg::Phys(PReg::Rax));
            }
            if let Some(r) = ret {
                def!(*r);
            }
            if let Some(r2) = ret2 {
                def!(*r2);
            }
            (
                0,
                if is_final_diverging_call {
                    NO_CLOBBER
                } else {
                    call_clobber_id
                },
            )
        }
        MInst::TailCallDirect {
            args, varargs_al, ..
        } => {
            for &a in args {
                use_r!(a);
            }
            if varargs_al.is_some() {
                use_r!(Reg::Phys(PReg::Rax));
            }
            (0, NO_CLOBBER)
        }
        MInst::InlineAsm {
            inputs,
            outputs,
            clobbers,
            xmm_clobber_mask,
            ..
        } => {
            for &(_, r) in inputs {
                use_r!(r);
            }
            for &(r, _) in outputs {
                def!(r);
            }
            let mut set = PRegSet::EMPTY;
            for &c in clobbers {
                set.insert(to_wpreg(c));
            }
            for x in 0..16u8 {
                if (*xmm_clobber_mask & (1u16 << x)) != 0 {
                    set.insert(to_wxmm(x));
                }
            }
            let cid = if set.is_empty() {
                NO_CLOBBER
            } else {
                ra.add_clobber_set(set)
            };
            (0, cid)
        }
        MInst::InlineAsmRendered(asm) => {
            for &(_, r) in &asm.in_gprs {
                use_r!(r);
            }
            let mut set = PRegSet::EMPTY;
            for bit in 0..16u8 {
                if (asm.clobber_mask & (1u16 << bit)) != 0 {
                    let pr = PReg::from_u8(bit);
                    if !matches!(pr, PReg::Rsp | PReg::R11)
                        && (rsp_frame_candidate || pr != PReg::Rbp)
                    {
                        set.insert(to_wpreg(pr));
                    }
                }
                if (asm.xmm_clobber_mask & (1u16 << bit)) != 0 {
                    set.insert(to_wxmm(bit));
                }
            }
            let cid = if set.is_empty() {
                NO_CLOBBER
            } else {
                ra.add_clobber_set(set)
            };
            (0, cid)
        }
        MInst::Ret { ret_regs } => {
            for &pr in ret_regs {
                use_r!(Reg::Phys(pr));
            }
            (0, NO_CLOBBER)
        }
        MInst::AluRM { .. } | MInst::ParallelCopy(_) => {
            unreachable!("AluRM/ParallelCopy must be eliminated before Wimmer")
        }
        MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::MFence
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::MovVecWide { .. }
        | MInst::Trap => (0, NO_CLOBBER),
    }
}

/// Apply `ra_out.allocs[op_start..]` back to `inst` in the exact order of `push_inst_operands`.
pub(super) fn apply_inst_allocs(inst: &mut MInst, allocs: &[WPReg], mut k: usize) {
    macro_rules! take {
        ($r:expr) => {{
            let pr = from_wpreg(allocs[k]);
            k += 1;
            *$r = Reg::Phys(pr);
        }};
    }
    macro_rules! take_mem {
        ($mem:expr) => {{
            take!(&mut $mem.base);
            if let Some((ref mut idx, _)) = $mem.index {
                take!(idx);
            }
        }};
    }

    match inst {
        MInst::Mov { dst, src }
        | MInst::Mov32 { dst, src }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. }
        | MInst::FloatCastXmm { dst, src, .. } => {
            take!(dst);
            take!(src);
        }
        MInst::RotateCl { dst, src, cnt, .. } => {
            take!(dst);
            take!(src);
            take!(cnt);
        }
        MInst::AluRR { dst, lhs, rhs, .. }
        | MInst::AdcRR { dst, lhs, rhs }
        | MInst::Div { dst, lhs, rhs, .. }
        | MInst::MulHi { dst, lhs, rhs, .. } => {
            take!(dst);
            take!(lhs);
            take!(rhs);
        }
        MInst::AluRI { dst, lhs, .. } | MInst::AdcRI { dst, lhs, .. } => {
            take!(dst);
            take!(lhs);
        }
        MInst::ShrdImm { dst, lo, hi, .. } => {
            take!(dst);
            take!(lo);
            take!(hi);
        }
        MInst::AddCarry {
            dst_lo,
            carry,
            lhs,
            rhs,
        } => {
            take!(dst_lo);
            take!(lhs);
            take!(rhs);
            if let Some(c) = carry {
                take!(c);
            }
        }
        MInst::AluOverflow {
            dst, ovf, lhs, rhs, ..
        } => {
            take!(dst);
            take!(lhs);
            take!(rhs);
            take!(ovf);
        }
        MInst::CMov {
            dst,
            src,
            fallback,
            ..
        } => {
            take!(dst);
            take!(fallback);
            take!(src);
        }
        MInst::MulWide {
            dst_lo,
            dst_hi,
            lhs,
            rhs,
            ..
        } => {
            take!(dst_lo);
            take!(dst_hi);
            take!(lhs);
            take!(rhs);
        }
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. } => {
            take!(dst);
        }
        MInst::Load { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            take!(dst);
            take_mem!(mem);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            take_mem!(mem);
            take!(src);
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => {
            take_mem!(mem);
        }
        MInst::CmpRR { lhs, rhs, .. } => {
            take!(lhs);
            take!(rhs);
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            take!(lhs);
        }
        MInst::CmpRM { reg, mem, .. } => {
            take!(reg);
            take_mem!(mem);
        }
        MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => {
            take!(src);
        }
        MInst::Simd128Xmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                take!(d);
            }
        }
        MInst::SimdWideXmm {
            rhs_mem,
            bitmask_dst,
            ..
        } => {
            if let Some(d) = bitmask_dst {
                take!(d);
            }
            if let Some(mem) = rhs_mem {
                take_mem!(mem);
            }
        }
        MInst::JumpTable { idx, tmp, .. } => {
            take!(tmp);
            take!(idx);
        }
        MInst::CallDirect {
            args, ret, ret2, ..
        } => {
            for a in args {
                take!(a);
            }
            if let Some(r) = ret {
                take!(r);
            }
            if let Some(r2) = ret2 {
                take!(r2);
            }
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
            ..
        } => {
            take!(target);
            for a in args {
                take!(a);
            }
            if let Some(r) = ret {
                take!(r);
            }
            if let Some(r2) = ret2 {
                take!(r2);
            }
        }
        MInst::TailCallDirect { args, .. } => {
            for a in args {
                take!(a);
            }
        }
        MInst::InlineAsm {
            inputs, outputs, ..
        } => {
            for (_, r) in inputs {
                take!(r);
            }
            for (r, _) in outputs {
                take!(r);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for (_, r) in &mut asm.in_gprs {
                take!(r);
            }
        }
        MInst::Ret { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::MFence
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::MovVecWide { .. }
        | MInst::Trap => {}
        MInst::AluRM { .. } | MInst::ParallelCopy(_) => unreachable!(),
    }
    let _ = k;
}

pub(super) fn visit_inst_uses(inst: &MInst, mut f: impl FnMut(Reg)) {
    macro_rules! mem_f {
        ($mem:expr) => {{
            f($mem.base);
            if let Some((idx, _)) = $mem.index {
                f(idx);
            }
        }};
    }
    match inst {
        MInst::Mov { src, .. }
        | MInst::Mov32 { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. }
        | MInst::RotateImm { src, .. }
        | MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::FloatCastXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => f(*src),
        MInst::RotateCl { src, cnt, .. } => {
            f(*src);
            f(*cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } => {
            f(*lhs);
            f(*rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            f(*lo);
            f(*hi);
        }
        MInst::AluRI { lhs, .. }
        | MInst::AdcRI { lhs, .. }
        | MInst::CmpRI { lhs, .. }
        | MInst::TestRI { lhs, .. } => f(*lhs),
        MInst::CMov { src, fallback, .. } => {
            f(*src);
            f(*fallback);
        }
        MInst::JumpTable { idx, .. } => f(*idx),
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => mem_f!(mem),
        MInst::CmpRM { reg, mem, .. } => {
            f(*reg);
            mem_f!(mem);
        }
        MInst::AluRM { dst, mem, .. } => {
            f(*dst);
            mem_f!(mem);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            mem_f!(mem);
            f(*src);
        }
        MInst::SimdWideXmm { rhs_mem, .. } => {
            if let Some(mem) = rhs_mem {
                mem_f!(mem);
            }
        }
        MInst::CallDirect { args, .. } | MInst::TailCallDirect { args, .. } => {
            for &a in args {
                f(a);
            }
        }
        MInst::CallIndirect { target, args, .. } => {
            f(*target);
            for &a in args {
                f(a);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(_, s) in pairs {
                f(s);
            }
        }
        MInst::InlineAsm { inputs, .. } => {
            for &(_, r) in inputs {
                f(r);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for &(_, r) in &asm.in_gprs {
                f(r);
            }
            for x in &asm.in_xmms {
                if let MAsmXmmIn::FromGpr { src, .. } = x {
                    f(*src);
                }
            }
        }
        MInst::MovImm { .. }
        | MInst::SetCc { .. }
        | MInst::LeaSymbol { .. }
        | MInst::SlotAddr { .. }
        | MInst::MovFromXmm { .. }
        | MInst::MovHiFromXmm { .. }
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatCmpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::Simd128Xmm { .. }
        | MInst::MovVecWide { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::MFence
        | MInst::Trap => {}
    }
}

pub(super) fn visit_inst_defs(inst: &MInst, mut f: impl FnMut(Reg)) {
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRM { dst, .. }
        | MInst::Div { dst, .. }
        | MInst::MulHi { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatCastXmm { dst, .. } => f(*dst),
        MInst::JumpTable { tmp, .. } => f(*tmp),
        MInst::MulWide { dst_lo, dst_hi, .. } => {
            f(*dst_lo);
            f(*dst_hi);
        }
        MInst::AddCarry { dst_lo, carry, .. } => {
            f(*dst_lo);
            if let Some(c) = carry {
                f(*c);
            }
        }
        MInst::AluOverflow { dst, ovf, .. } => {
            f(*dst);
            f(*ovf);
        }
        MInst::Simd128Xmm { bitmask_dst, .. } | MInst::SimdWideXmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                f(*d);
            }
        }
        MInst::CallDirect { ret, ret2, .. } | MInst::CallIndirect { ret, ret2, .. } => {
            if let Some(r) = ret {
                f(*r);
            }
            if let Some(r2) = ret2 {
                f(*r2);
            }
        }
        MInst::InlineAsm { outputs, .. } => {
            for &(r, _) in outputs {
                f(r);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(d, _) in pairs {
                f(d);
            }
        }
        _ => {}
    }
}

pub(super) fn rewrite_inst_uses(inst: &mut MInst, mut f: impl FnMut(&mut Reg)) {
    macro_rules! mem_f {
        ($mem:expr) => {{
            f(&mut $mem.base);
            if let Some((ref mut idx, _)) = $mem.index {
                f(idx);
            }
        }};
    }
    match inst {
        MInst::Mov { src, .. }
        | MInst::Mov32 { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. }
        | MInst::RotateImm { src, .. }
        | MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::FloatCastXmm { src, .. }
        | MInst::BroadcastVec256 { src, .. } => f(src),
        MInst::RotateCl { src, cnt, .. } => {
            f(src);
            f(cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            f(lo);
            f(hi);
        }
        MInst::AluRI { lhs, .. }
        | MInst::AdcRI { lhs, .. }
        | MInst::CmpRI { lhs, .. }
        | MInst::TestRI { lhs, .. } => f(lhs),
        MInst::CMov { src, fallback, .. } => {
            f(src);
            f(fallback);
        }
        MInst::JumpTable { idx, .. } => f(idx),
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => mem_f!(mem),
        MInst::CmpRM { reg, mem, .. } => {
            f(reg);
            mem_f!(mem);
        }
        MInst::AluRM { dst, mem, .. } => {
            f(dst);
            mem_f!(mem);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            mem_f!(mem);
            f(src);
        }
        MInst::SimdWideXmm { rhs_mem, .. } => {
            if let Some(mem) = rhs_mem {
                mem_f!(mem);
            }
        }
        MInst::CallDirect { args, .. } | MInst::TailCallDirect { args, .. } => {
            for a in args {
                f(a);
            }
        }
        MInst::CallIndirect { target, args, .. } => {
            f(target);
            for a in args {
                f(a);
            }
        }
        MInst::InlineAsm { inputs, .. } => {
            for (_, r) in inputs {
                f(r);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for (_, r) in &mut asm.in_gprs {
                f(r);
            }
            for x in &mut asm.in_xmms {
                if let MAsmXmmIn::FromGpr { src, .. } = x {
                    f(src);
                }
            }
        }
        MInst::ParallelCopy(pairs) => {
            for (_, s) in pairs {
                f(s);
            }
        }
        _ => {}
    }
}

pub(super) fn rewrite_inst_defs(inst: &mut MInst, mut f: impl FnMut(&mut Reg)) {
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRM { dst, .. }
        | MInst::Div { dst, .. }
        | MInst::MulHi { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatCastXmm { dst, .. } => f(dst),
        MInst::JumpTable { tmp, .. } => f(tmp),
        MInst::MulWide { dst_lo, dst_hi, .. } => {
            f(dst_lo);
            f(dst_hi);
        }
        MInst::AddCarry { dst_lo, carry, .. } => {
            f(dst_lo);
            if let Some(c) = carry {
                f(c);
            }
        }
        MInst::AluOverflow { dst, ovf, .. } => {
            f(dst);
            f(ovf);
        }
        MInst::Simd128Xmm { bitmask_dst, .. } | MInst::SimdWideXmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                f(d);
            }
        }
        MInst::CallDirect { ret, ret2, .. } | MInst::CallIndirect { ret, ret2, .. } => {
            if let Some(r) = ret {
                f(r);
            }
            if let Some(r2) = ret2 {
                f(r2);
            }
        }
        MInst::InlineAsm { outputs, .. } => {
            for (r, _) in outputs {
                f(r);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for (d, _) in pairs {
                f(d);
            }
        }
        _ => {}
    }
}
