use super::*;

fn simd128_is_sha_ni(op: kfrc_body::Simd128Op) -> bool {
    matches!(
        op,
        kfrc_body::Simd128Op::Sha1NextE
            | kfrc_body::Simd128Op::Sha1Msg1
            | kfrc_body::Simd128Op::Sha1Msg2
            | kfrc_body::Simd128Op::Sha1Rnds4(_)
            | kfrc_body::Simd128Op::Sha256Rnds2
            | kfrc_body::Simd128Op::Sha256Msg1
            | kfrc_body::Simd128Op::Sha256Msg2
    )
}

fn simd128_is_commutative(op: kfrc_body::Simd128Op) -> bool {
    matches!(
        op,
        kfrc_body::Simd128Op::BitAnd
            | kfrc_body::Simd128Op::BitOr
            | kfrc_body::Simd128Op::BitXor
            | kfrc_body::Simd128Op::Add8
            | kfrc_body::Simd128Op::Add16
            | kfrc_body::Simd128Op::Add32
            | kfrc_body::Simd128Op::Add64
            | kfrc_body::Simd128Op::MulLo16
            | kfrc_body::Simd128Op::MulHiU16
            | kfrc_body::Simd128Op::CmpEq8
            | kfrc_body::Simd128Op::CmpEq16
            | kfrc_body::Simd128Op::CmpEq32
            | kfrc_body::Simd128Op::CmpEq64
            | kfrc_body::Simd128Op::MinU8
            | kfrc_body::Simd128Op::MaxU8
            | kfrc_body::Simd128Op::PsadBw
            | kfrc_body::Simd128Op::PmaddWd
    )
}

/// Returns true when a 128-bit SIMD op has multi-step scratch expansion requiring
/// strict `EarlyDef` on `dst` (preventing aliasing with `tmp1`/`tmp2` and all inputs).
fn simd128_needs_strict_early_def(op: kfrc_body::Simd128Op) -> bool {
    matches!(
        op,
        kfrc_body::Simd128Op::CmpGtU8
            | kfrc_body::Simd128Op::CmpGtU16
            | kfrc_body::Simd128Op::CmpGtU32
            | kfrc_body::Simd128Op::CmpLtU8
            | kfrc_body::Simd128Op::CmpLtU16
            | kfrc_body::Simd128Op::CmpLtU32
            | kfrc_body::Simd128Op::CmpLtS8
            | kfrc_body::Simd128Op::CmpLtS16
            | kfrc_body::Simd128Op::CmpLtS32
            | kfrc_body::Simd128Op::MinS8
            | kfrc_body::Simd128Op::MaxS8
    )
}

/// A destructive two-address operation may reuse either input only if it
/// commutes. Otherwise tie the destination to the left input, excluding the
/// right input and any extra sources. Three-address encodings need no tie.
fn binary_def(three_address: bool, commutes: bool) -> (OperandKind, u8) {
    if three_address {
        (OperandKind::Def, 0)
    } else if commutes {
        (OperandKind::Def, INST_REUSE_HINT | INST_REUSE_COMMUTES)
    } else {
        (OperandKind::TiedDef(1), 0)
    }
}

/// The collection and writeback passes must agree on the order of *slots*.
/// This differs from a liveness walk: tied defs refer to a slot index,
/// fixed registers consume a slot, and dummy SIMD operands consume none.
trait Slots {
    fn gpr(&mut self, reg: &mut Reg, kind: OperandKind);
    fn xmm(&mut self, reg: &mut XmmOperand, kind: OperandKind);

    fn fixed(&mut self, reg: WReg);

    fn mem(&mut self, mem: &mut MemOp) {
        self.gpr(&mut mem.base, OperandKind::Use);
        if let Some((idx, _)) = &mut mem.index {
            self.gpr(idx, OperandKind::Use);
        }
    }

    fn unused_xmm(&mut self, _dst: &mut XmmOperand, _src: XmmOperand) {}
}

struct Collect<'a> {
    operands: &'a mut Vec<Operand>,
    rsp_frame_candidate: bool,
}

impl Slots for Collect<'_> {
    fn fixed(&mut self, reg: WReg) {
        self.operands.push(Operand::new(reg, OperandKind::Use));
    }

    fn gpr(&mut self, reg: &mut Reg, kind: OperandKind) {
        self.operands.push(Operand::new(to_wreg(*reg), kind));
    }

    fn xmm(&mut self, reg: &mut XmmOperand, kind: OperandKind) {
        self.operands.push(Operand::new(to_wxmm_op(*reg), kind));
    }

    fn mem(&mut self, mem: &mut MemOp) {
        // Model the candidate frame without modifying the original address.
        let mut base = mem.base;
        if self.rsp_frame_candidate && base == Reg::Phys(PReg::Rbp) && mem.disp < 0 {
            base = Reg::Phys(PReg::Rsp);
        }
        self.gpr(&mut base, OperandKind::Use);
        if let Some((idx, _)) = &mut mem.index {
            self.gpr(idx, OperandKind::Use);
        }
    }
}

struct Assign<'a> {
    regs: &'a [WPReg],
    next: usize,
}

impl Slots for Assign<'_> {
    fn fixed(&mut self, _: WReg) {
        self.next += 1;
    }

    fn gpr(&mut self, reg: &mut Reg, _: OperandKind) {
        *reg = Reg::Phys(from_wpreg(self.regs[self.next]));
        self.next += 1;
    }

    fn xmm(&mut self, reg: &mut XmmOperand, _: OperandKind) {
        *reg = XmmOperand::Phys(XmmReg(from_wxmm(self.regs[self.next])));
        self.next += 1;
    }

    fn unused_xmm(&mut self, dst: &mut XmmOperand, src: XmmOperand) {
        *dst = src;
    }
}

pub(super) fn apply_inst_allocs(
    inst: &mut MInst,
    allocs: &[WPReg],
    allocated: crate::wimmer::RaInst,
    use_vex_128: bool,
) {
    let start = allocated.op_start as usize;
    let mut slots = Assign {
        regs: allocs,
        next: start,
    };
    walk_slots(inst, &mut slots, use_vex_128);
    debug_assert_eq!(slots.next - start, usize::from(allocated.op_len));
}

fn call_args(
    slots: &mut impl Slots,
    args: &mut [Reg],
    xmm_args: &mut [(u8, XmmOperand)],
    variadic: bool,
) {
    for a in args {
        slots.gpr(a, OperandKind::Use);
    }
    for (_, x) in xmm_args {
        slots.xmm(x, OperandKind::Use);
    }
    if variadic {
        slots.fixed(WReg::preg(to_wpreg(PReg::Rax)));
    }
}

fn walk_slots(inst: &mut MInst, slots: &mut impl Slots, use_vex_128: bool) -> u8 {
    use OperandKind::{Def, EarlyDef, TiedDef, Use};

    match inst {
        MInst::Mov { dst, src } => {
            slots.gpr(dst, Def);
            slots.gpr(src, Use);
            INST_IS_MOVE
        }
        MInst::MovXmm { dst, src } => {
            slots.xmm(dst, Def);
            slots.xmm(src, Use);
            INST_IS_MOVE
        }
        MInst::ZeroXmm { dst } => {
            slots.xmm(dst, Def);
            0
        }
        MInst::Mov32 { dst, src }
        | MInst::Movsx { dst, src, .. }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. } => {
            slots.gpr(dst, Def);
            slots.gpr(src, Use);
            INST_REUSE_HINT
        }
        MInst::RotateCl { dst, src, cnt, .. } => {
            slots.gpr(dst, TiedDef(1));
            slots.gpr(src, Use);
            slots.gpr(cnt, Use);
            0
        }
        MInst::AluRR {
            op, dst, lhs, rhs, ..
        } => {
            let comm = matches!(
                op,
                AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor | AluOp::Imul
            );
            let (kind, flags) = binary_def(false, comm);
            slots.gpr(dst, kind);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            flags
        }
        MInst::AluRI { dst, lhs, .. }
        | MInst::AddCarryImm { dst, lhs, .. }
        | MInst::AdcRI { dst, lhs, .. } => {
            slots.gpr(dst, Def);
            slots.gpr(lhs, Use);
            INST_REUSE_HINT
        }
        MInst::AdcRR { dst, lhs, rhs } => {
            slots.gpr(dst, Def);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            INST_REUSE_HINT | INST_REUSE_COMMUTES
        }
        MInst::ShrdImm { dst, lo, hi, .. } => {
            slots.gpr(dst, TiedDef(1));
            slots.gpr(lo, Use);
            slots.gpr(hi, Use);
            0
        }
        MInst::ShrdCl { dst, lo, hi, cnt } => {
            slots.gpr(dst, TiedDef(1));
            slots.gpr(lo, Use);
            slots.gpr(hi, Use);
            slots.gpr(cnt, Use);
            0
        }
        MInst::AddCarry {
            dst_lo,
            carry,
            lhs,
            rhs,
        } => {
            slots.gpr(dst_lo, Def);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            if let Some(c) = carry {
                slots.gpr(c, Def);
            }
            INST_REUSE_HINT | INST_REUSE_COMMUTES
        }
        MInst::AluOverflow {
            is_sub,
            dst,
            ovf,
            lhs,
            rhs,
            ..
        } => {
            slots.gpr(dst, Def);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            slots.gpr(ovf, Def);
            if *is_sub {
                INST_REUSE_HINT
            } else {
                INST_REUSE_HINT | INST_REUSE_COMMUTES
            }
        }
        MInst::CMov {
            dst, src, fallback, ..
        } => {
            slots.gpr(dst, Def);
            slots.gpr(fallback, Use);
            slots.gpr(src, Use);
            INST_REUSE_HINT | INST_REUSE_COMMUTES
        }
        MInst::Div { dst, lhs, rhs, .. } | MInst::MulHi { dst, lhs, rhs, .. } => {
            slots.gpr(dst, Def);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            0
        }
        MInst::DivRem {
            dst_q,
            dst_r,
            lhs,
            rhs,
            ..
        } => {
            slots.gpr(dst_q, Def);
            slots.gpr(dst_r, Def);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            0
        }
        MInst::MulWide {
            dst_lo,
            dst_hi,
            lhs,
            rhs,
            ..
        } => {
            slots.gpr(dst_lo, Def);
            slots.gpr(dst_hi, Def);
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            0
        }
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::LeaTable { dst, .. }
        | MInst::SlotAddr { dst, .. } => {
            slots.gpr(dst, Def);
            0
        }
        MInst::MovFromXmm { dst, xmm, .. } => {
            slots.gpr(dst, Def);
            slots.xmm(xmm, Use);
            0
        }
        MInst::MovHiFromXmm { dst, xmm, tmp } => {
            slots.gpr(dst, Def);
            slots.xmm(xmm, Use);
            slots.xmm(tmp, EarlyDef);
            0
        }
        MInst::MovToXmm { xmm, src, .. } => {
            slots.xmm(xmm, Def);
            slots.gpr(src, Use);
            0
        }
        MInst::MovHiToXmm { dst, lo, src, tmp } => {
            slots.xmm(dst, Def);
            slots.xmm(lo, Use);
            slots.gpr(src, Use);
            slots.xmm(tmp, EarlyDef);
            INST_REUSE_HINT
        }
        MInst::FloatCmpXmm { dst, lhs, rhs, .. } => {
            slots.gpr(dst, Def);
            slots.xmm(lhs, Use);
            slots.xmm(rhs, Use);
            0
        }
        MInst::FloatBinOpXmm {
            op, dst, lhs, rhs, ..
        } => {
            let comm = matches!(op, kfrc_body::BinaryOp::Add | kfrc_body::BinaryOp::Mul);
            let (kind, flags) = binary_def(use_vex_128, comm);
            slots.xmm(dst, kind);
            slots.xmm(lhs, Use);
            slots.xmm(rhs, Use);
            flags
        }
        MInst::FloatToFloatXmm { dst, src, .. } => {
            slots.xmm(dst, Def);
            slots.xmm(src, Use);
            INST_REUSE_HINT
        }
        MInst::IntToFloatXmm {
            dst, src, tmp_gpr, ..
        } => {
            slots.xmm(dst, Def);
            slots.gpr(src, Use);
            if let Some(t) = tmp_gpr {
                slots.gpr(t, EarlyDef);
            }
            0
        }
        MInst::FloatToIntXmm {
            dst,
            src,
            tmp_xmm1,
            tmp_xmm2,
            ..
        } => {
            slots.gpr(dst, Def);
            slots.xmm(src, Use);
            if let Some(t1) = tmp_xmm1 {
                slots.xmm(t1, EarlyDef);
            }
            if let Some(t2) = tmp_xmm2 {
                slots.xmm(t2, EarlyDef);
            }
            0
        }
        MInst::FloatUnaryXmm {
            op, dst, lhs, rhs, ..
        } => {
            if *op == kfrc_body::FloatIntrinsic::Sqrt {
                slots.xmm(dst, Def);
                slots.xmm(lhs, Use);
                INST_REUSE_HINT
            } else {
                // MinNum/MaxNum/Minimum/Maximum: EarlyDef prevents `dst == rhs`.
                slots.xmm(dst, EarlyDef);
                slots.xmm(lhs, Use);
                if let Some(r) = rhs {
                    slots.xmm(r, Use);
                }
                0
            }
        }
        MInst::Load { dst, mem, .. }
        | MInst::LoadSx { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            slots.gpr(dst, Def);
            slots.mem(mem);
            0
        }
        MInst::Store { mem, src, .. }
        | MInst::AtomicStore { mem, src, .. }
        | MInst::AluMR { mem, src, .. } => {
            slots.mem(mem);
            slots.gpr(src, Use);
            0
        }
        MInst::LoadFloat { dst, mem, .. } => {
            slots.xmm(dst, Def);
            slots.mem(mem);
            0
        }
        MInst::StoreFloat { src, mem, .. } => {
            slots.xmm(src, Use);
            slots.mem(mem);
            0
        }
        MInst::LoadXmm128 { xmm, mem } | MInst::LoadXmmInt { xmm, mem, .. } => {
            slots.xmm(xmm, Def);
            slots.mem(mem);
            0
        }
        MInst::StoreXmm128 { mem, xmm } => {
            slots.mem(mem);
            slots.xmm(xmm, Use);
            0
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::TestMI { mem, .. }
        | MInst::AluMI { mem, .. } => {
            slots.mem(mem);
            0
        }
        MInst::AluRM { dst, lhs, mem, .. } => {
            // `TiedDef(1)`: prefers `dst == lhs` (zero-copy `op dst, [mem]`), while strictly
            // forbidding `dst == mem.base` and `dst == mem.index` so `mov dst, lhs` never clobbers `mem`.
            slots.gpr(dst, TiedDef(1));
            slots.gpr(lhs, Use);
            slots.mem(mem);
            0
        }
        MInst::ZeroVecWide { dst, .. } => {
            slots.xmm(dst, Def);
            0
        }
        MInst::LoadVecWide { reg, mem, .. } => {
            slots.xmm(reg, Def);
            slots.mem(mem);
            0
        }
        MInst::StoreVecWide { mem, reg, .. } => {
            slots.mem(mem);
            slots.xmm(reg, Use);
            0
        }
        MInst::MovVecWide { dst, src, .. } => {
            slots.xmm(dst, Def);
            slots.xmm(src, Use);
            INST_IS_MOVE
        }
        MInst::BroadcastVecWide { dst, src, .. } => {
            slots.xmm(dst, Def);
            slots.gpr(src, Use);
            0
        }
        MInst::Vpternlogq512 {
            dst,
            src1,
            src2,
            src3,
            src3_mem,
            ..
        } => {
            slots.xmm(dst, TiedDef(1));
            slots.xmm(src1, Use);
            slots.xmm(src2, Use);
            if let Some(mem) = src3_mem {
                slots.mem(mem);
                slots.unused_xmm(src3, *src2);
            } else {
                slots.xmm(src3, Use);
            }
            0
        }
        MInst::SimdWideXmm {
            op,
            dst,
            lhs,
            rhs,
            rhs_mem,
            bitmask_dst,
            tmp,
            ..
        } => {
            if op.is_bitmask() {
                if let Some(d) = bitmask_dst {
                    slots.gpr(d, Def);
                }
                slots.xmm(lhs, Use);
                slots.unused_xmm(dst, *lhs);
                slots.unused_xmm(rhs, *lhs);
            } else if op.is_unary() {
                slots.xmm(dst, Def);
                slots.xmm(lhs, Use);
                slots.unused_xmm(rhs, *lhs);
            } else {
                // When an EarlyDef `tmp` scratch is present (e.g. `CmpGtU8`/`CmpLtU8`),
                // `dst` must ALSO be `EarlyDef` so Wimmer enforces `dst != tmp`!
                if tmp.is_some() {
                    slots.xmm(dst, EarlyDef);
                } else {
                    slots.xmm(dst, Def);
                }
                slots.xmm(lhs, Use);
                if let Some(mem) = rhs_mem {
                    slots.mem(mem);
                    slots.unused_xmm(rhs, *lhs);
                } else {
                    slots.xmm(rhs, Use);
                }
                if let Some(t) = tmp {
                    slots.xmm(t, EarlyDef);
                }
            }
            0
        }
        MInst::CmpRR { lhs, rhs, .. } | MInst::Bt { lhs, rhs, .. } => {
            slots.gpr(lhs, Use);
            slots.gpr(rhs, Use);
            0
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            slots.gpr(lhs, Use);
            0
        }
        MInst::CmpRM { reg, mem, .. } | MInst::TestRM { reg, mem, .. } => {
            slots.gpr(reg, Use);
            slots.mem(mem);
            0
        }
        MInst::Simd128Xmm {
            op,
            dst,
            lhs,
            rhs,
            bitmask_dst,
            tmp1,
            tmp2,
            aux_xmm0,
        } => {
            if op.is_bitmask() {
                if let Some(d) = bitmask_dst {
                    slots.gpr(d, Def);
                }
                slots.xmm(lhs, Use);
                slots.unused_xmm(dst, *lhs);
                slots.unused_xmm(rhs, *lhs);
                if let Some(t1) = tmp1 {
                    slots.xmm(t1, EarlyDef);
                }
                0
            } else if op.is_unary() {
                slots.xmm(dst, Def);
                slots.xmm(lhs, Use);
                slots.unused_xmm(rhs, *lhs);
                INST_REUSE_HINT
            } else {
                let (kind, flags) =
                    if tmp1.is_some() || tmp2.is_some() || simd128_needs_strict_early_def(*op) {
                        (EarlyDef, 0)
                    } else if simd128_is_sha_ni(*op) {
                        // SHA-NI stays destructive even in functions with AVX.
                        (TiedDef(1), 0)
                    } else {
                        binary_def(use_vex_128, simd128_is_commutative(*op))
                    };
                slots.xmm(dst, kind);
                slots.xmm(lhs, Use);
                slots.xmm(rhs, Use);
                if let Some(a0) = aux_xmm0 {
                    slots.xmm(a0, Use);
                }
                if let Some(t1) = tmp1 {
                    slots.xmm(t1, EarlyDef);
                }
                if let Some(t2) = tmp2 {
                    slots.xmm(t2, EarlyDef);
                }
                flags
            }
        }
        MInst::JumpTable { idx, tmp, .. } => {
            slots.gpr(tmp, EarlyDef);
            slots.gpr(idx, Use);
            0
        }
        MInst::CallDirect {
            args,
            ret,
            ret2,
            xmm_args,
            xmm_rets,
            varargs_al,
            extra_rets,
            ..
        } => {
            call_args(slots, args, xmm_args, varargs_al.is_some());
            if let Some(r) = ret {
                slots.gpr(r, Def);
            }
            if let Some(r) = ret2 {
                slots.gpr(r, Def);
            }
            for (_, r) in extra_rets {
                slots.gpr(r, Def);
            }
            for (_, x) in xmm_rets {
                slots.xmm(x, Def);
            }
            0
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
            xmm_args,
            xmm_rets,
            varargs_al,
            ..
        } => {
            slots.gpr(target, Use);
            call_args(slots, args, xmm_args, varargs_al.is_some());
            if let Some(r) = ret {
                slots.gpr(r, Def);
            }
            if let Some(r) = ret2 {
                slots.gpr(r, Def);
            }
            for (_, x) in xmm_rets {
                slots.xmm(x, Def);
            }
            0
        }
        MInst::TailCallDirect {
            args,
            xmm_args,
            varargs_al,
            ..
        } => {
            call_args(slots, args, xmm_args, varargs_al.is_some());
            0
        }
        MInst::InlineAsm {
            inputs, outputs, ..
        } => {
            for (_, r) in inputs {
                slots.gpr(r, Use);
            }
            for (r, _) in outputs {
                slots.gpr(r, Def);
            }
            0
        }
        MInst::InlineAsmRendered(asm) => {
            for (_, r) in &mut asm.in_gprs {
                slots.gpr(r, Use);
            }
            0
        }
        MInst::Ret { ret_regs, ret_xmms } => {
            for pr in ret_regs {
                slots.fixed(WReg::preg(to_wpreg(*pr)));
            }
            for xr in ret_xmms {
                slots.fixed(WReg::preg(to_wxmm(xr.0)));
            }
            0
        }
        MInst::ParallelCopy(_) | MInst::ParallelCopyXmm(_) => {
            unreachable!("ParallelCopy/ParallelCopyXmm must be eliminated before Wimmer")
        }
        MInst::Jmp { .. } | MInst::Jcc { .. } | MInst::MFence | MInst::VZeroUpper | MInst::Trap => {
            0
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_inst_operands(
    inst: &mut MInst,
    ra: &mut RaFunc,
    call_clobber_id: u16,
    cold_preserve_most_clobber_id: u16,
    div_clobber_id: u16,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
    is_final_diverging_call: bool,
    rsp_frame_candidate: bool,
    use_vex_128: bool,
) -> (u8, u16) {
    let mut slots = Collect {
        operands: &mut ra.operands,
        rsp_frame_candidate,
    };
    let flags = walk_slots(inst, &mut slots, use_vex_128);

    let mut add_mask = |set: PRegSet| {
        if set.is_empty() {
            NO_CLOBBER
        } else {
            ra.add_clobber_set(set)
        }
    };
    let clobber = match &*inst {
        MInst::Div { .. } | MInst::MulHi { .. } | MInst::DivRem { .. } | MInst::MulWide { .. } => {
            div_clobber_id
        }
        MInst::CallDirect { .. } | MInst::CallIndirect { .. } if is_final_diverging_call => {
            NO_CLOBBER
        }
        MInst::CallDirect {
            symbol,
            has_wide_vec_arg,
            preserve_most,
            ..
        } => {
            if let Some(&mask) = callee_ipra.and_then(|m| m.get(symbol)) {
                let mut mask = mask;
                // vzeroupper before a non-wide call invalidates all live upper lanes.
                if use_vex_128 && !*has_wide_vec_arg {
                    mask.xmm_mask = 0xFFFF;
                }
                add_mask(ipra_mask_to_wimmer_clobber_set(mask))
            } else if *preserve_most {
                cold_preserve_most_clobber_id
            } else {
                call_clobber_id
            }
        }
        MInst::CallIndirect { .. } => call_clobber_id,
        MInst::InlineAsm {
            clobbers,
            xmm_clobber_mask,
            ..
        } => {
            let mut set = PRegSet::EMPTY;
            for &c in clobbers {
                set.insert(to_wpreg(c));
            }
            for x in 0..16u8 {
                if (*xmm_clobber_mask & (1u16 << x)) != 0 {
                    set.insert(to_wxmm(x));
                }
            }
            add_mask(set)
        }
        MInst::InlineAsmRendered(asm) => {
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
            add_mask(set)
        }
        _ => NO_CLOBBER,
    };
    (flags, clobber)
}
