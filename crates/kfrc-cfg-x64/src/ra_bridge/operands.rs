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

/// Returns true when a 128-bit SIMD op uses native 2-address `op dst_lhs, rhs`
/// encoding where `dst` prefers `lhs` (`TiedDef(1)`) and must not alias `rhs`
/// (or `aux_xmm0` for `Sha256Rnds2`).
fn simd128_uses_tied_def(op: kfrc_body::Simd128Op, use_vex_128: bool) -> bool {
    if simd128_needs_strict_early_def(op) {
        return false;
    }
    if simd128_is_sha_ni(op) {
        return true;
    }
    !use_vex_128 && !simd128_is_commutative(op)
}

/// Push operands of `inst` to `ra.operands` in the EXACT order that `apply_inst_allocs` reads.
/// Returns `(flags, clobber_id)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn push_inst_operands(
    inst: &MInst,
    ra: &mut RaFunc,
    call_clobber_id: u16,
    cold_preserve_most_clobber_id: u16,
    div_clobber_id: u16,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
    is_final_diverging_call: bool,
    rsp_frame_candidate: bool,
    use_vex_128: bool,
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
    macro_rules! tied_def {
        ($r:expr, $k:expr) => {
            ra.operands
                .push(Operand::new(to_wreg($r), OperandKind::TiedDef($k)))
        };
    }
    macro_rules! use_r {
        ($r:expr) => {
            ra.operands.push(Operand::new(to_wreg($r), OperandKind::Use))
        };
    }
    macro_rules! def_x {
        ($x:expr) => {
            ra.operands
                .push(Operand::new(to_wxmm_op($x), OperandKind::Def))
        };
    }
    macro_rules! early_def_x {
        ($x:expr) => {
            ra.operands
                .push(Operand::new(to_wxmm_op($x), OperandKind::EarlyDef))
        };
    }
    macro_rules! tied_def_x {
        ($x:expr, $k:expr) => {
            ra.operands
                .push(Operand::new(to_wxmm_op($x), OperandKind::TiedDef($k)))
        };
    }
    macro_rules! use_x {
        ($x:expr) => {
            ra.operands
                .push(Operand::new(to_wxmm_op($x), OperandKind::Use))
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
        MInst::MovXmm { dst, src } => {
            def_x!(*dst);
            use_x!(*src);
            (INST_IS_MOVE, NO_CLOBBER)
        }
        MInst::ZeroXmm { dst } => {
            def_x!(*dst);
            (0, NO_CLOBBER)
        }
        MInst::Mov32 { dst, src }
        | MInst::Movsx { dst, src, .. }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. } => {
            def!(*dst);
            use_r!(*src);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::RotateCl { dst, src, cnt, .. } => {
            tied_def!(*dst, 1);
            use_r!(*src);
            use_r!(*cnt);
            (0, NO_CLOBBER)
        }
        MInst::AluRR {
            op, dst, lhs, rhs, ..
        } => {
            let comm = matches!(
                op,
                AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor | AluOp::Imul
            );
            if comm {
                def!(*dst);
                use_r!(*lhs);
                use_r!(*rhs);
                (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
            } else {
                // Non-commutative 2-address GPR op (Sub/Shl/Shr/Sar): prefer `dst == lhs`
                // and forbid `dst == rhs` (eliminating R11 scratch bounces).
                tied_def!(*dst, 1);
                use_r!(*lhs);
                use_r!(*rhs);
                (0, NO_CLOBBER)
            }
        }
        MInst::AluRI { dst, lhs, .. }
        | MInst::AddCarryImm { dst, lhs, .. }
        | MInst::AdcRI { dst, lhs, .. } => {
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
            tied_def!(*dst, 1);
            use_r!(*lo);
            use_r!(*hi);
            (0, NO_CLOBBER)
        }
        MInst::ShrdCl { dst, lo, hi, cnt } => {
            tied_def!(*dst, 1);
            use_r!(*lo);
            use_r!(*hi);
            use_r!(*cnt);
            (0, NO_CLOBBER)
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
        MInst::DivRem {
            dst_q,
            dst_r,
            lhs,
            rhs,
            ..
        } => {
            def!(*dst_q);
            def!(*dst_r);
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
        | MInst::LeaSymbol { dst, .. } | MInst::LeaTable { dst, .. }
        | MInst::SlotAddr { dst, .. } => {
            def!(*dst);
            (0, NO_CLOBBER)
        }
        MInst::MovFromXmm { dst, xmm, .. } => {
            def!(*dst);
            use_x!(*xmm);
            (0, NO_CLOBBER)
        }
        MInst::MovHiFromXmm { dst, xmm, tmp } => {
            def!(*dst);
            use_x!(*xmm);
            early_def_x!(*tmp);
            (0, NO_CLOBBER)
        }
        MInst::MovToXmm { xmm, src, .. } => {
            def_x!(*xmm);
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::MovHiToXmm { dst, lo, src, tmp } => {
            def_x!(*dst);
            use_x!(*lo);
            use_r!(*src);
            early_def_x!(*tmp);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::FloatCmpXmm { dst, lhs, rhs, .. } => {
            def!(*dst);
            use_x!(*lhs);
            use_x!(*rhs);
            (0, NO_CLOBBER)
        }
        MInst::FloatBinOpXmm {
            op, dst, lhs, rhs, ..
        } => {
            let comm = matches!(op, kfrc_body::BinaryOp::Add | kfrc_body::BinaryOp::Mul);
            if use_vex_128 {
                def_x!(*dst);
                use_x!(*lhs);
                use_x!(*rhs);
                (0, NO_CLOBBER)
            } else if comm {
                def_x!(*dst);
                use_x!(*lhs);
                use_x!(*rhs);
                (INST_REUSE_HINT | INST_REUSE_COMMUTES, NO_CLOBBER)
            } else {
                // Non-commutative legacy SSE2 Sub/Div: TiedDef(1) prefers `dst == lhs`
                // (zero-copy 2-address) while strictly forbidding `dst == rhs`.
                tied_def_x!(*dst, 1);
                use_x!(*lhs);
                use_x!(*rhs);
                (0, NO_CLOBBER)
            }
        }
        MInst::FloatToFloatXmm { dst, src, .. } => {
            def_x!(*dst);
            use_x!(*src);
            (INST_REUSE_HINT, NO_CLOBBER)
        }
        MInst::IntToFloatXmm {
            dst, src, tmp_gpr, ..
        } => {
            def_x!(*dst);
            use_r!(*src);
            if let Some(t) = tmp_gpr {
                early_def!(*t);
            }
            (0, NO_CLOBBER)
        }
        MInst::FloatToIntXmm {
            dst,
            src,
            tmp_xmm1,
            tmp_xmm2,
            ..
        } => {
            def!(*dst);
            use_x!(*src);
            if let Some(t1) = tmp_xmm1 {
                early_def_x!(*t1);
            }
            if let Some(t2) = tmp_xmm2 {
                early_def_x!(*t2);
            }
            (0, NO_CLOBBER)
        }
        MInst::FloatUnaryXmm {
            op, dst, lhs, rhs, ..
        } => {
            if *op == kfrc_body::FloatIntrinsic::Sqrt {
                def_x!(*dst);
                use_x!(*lhs);
                (INST_REUSE_HINT, NO_CLOBBER)
            } else {
                // MinNum/MaxNum/Minimum/Maximum: EarlyDef prevents `dst == rhs`.
                early_def_x!(*dst);
                use_x!(*lhs);
                if let Some(r) = rhs {
                    use_x!(*r);
                }
                (0, NO_CLOBBER)
            }
        }
        MInst::Load { dst, mem, .. }
        | MInst::LoadSx { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            def!(*dst);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::Store { mem, src, .. }
        | MInst::AtomicStore { mem, src, .. }
        | MInst::AluMR { mem, src, .. } => {
            use_mem!(mem);
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::LoadFloat { dst, mem, .. } => {
            def_x!(*dst);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::StoreFloat { src, mem, .. } => {
            use_x!(*src);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::LoadXmm128 { xmm, mem } | MInst::LoadXmmInt { xmm, mem, .. } => {
            def_x!(*xmm);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::StoreXmm128 { mem, xmm } => {
            use_mem!(mem);
            use_x!(*xmm);
            (0, NO_CLOBBER)
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } | MInst::TestMI { mem, .. }
        | MInst::AluMI { mem, .. } => {
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::AluRM { dst, lhs, mem, .. } => {
            // `TiedDef(1)`: prefers `dst == lhs` (zero-copy `op dst, [mem]`), while strictly
            // forbidding `dst == mem.base` and `dst == mem.index` so `mov dst, lhs` never clobbers `mem`.
            tied_def!(*dst, 1);
            use_r!(*lhs);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::ZeroVecWide { dst, .. } => {
            def_x!(*dst);
            (0, NO_CLOBBER)
        }
        MInst::LoadVecWide { reg, mem, .. } => {
            def_x!(*reg);
            use_mem!(mem);
            (0, NO_CLOBBER)
        }
        MInst::StoreVecWide { mem, reg, .. } => {
            use_mem!(mem);
            use_x!(*reg);
            (0, NO_CLOBBER)
        }
        MInst::MovVecWide { dst, src, .. } => {
            def_x!(*dst);
            use_x!(*src);
            (INST_IS_MOVE, NO_CLOBBER)
        }
        MInst::BroadcastVecWide { dst, src, .. } => {
            def_x!(*dst);
            use_r!(*src);
            (0, NO_CLOBBER)
        }
        MInst::Vpternlogq512 {
            dst,
            src1,
            src2,
            src3,
            src3_mem,
            ..
        } => {
            tied_def_x!(*dst, 1);
            use_x!(*src1);
            use_x!(*src2);
            if let Some(mem) = src3_mem {
                use_mem!(mem);
            } else {
                use_x!(*src3);
            }
            (0, NO_CLOBBER)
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
                    def!(*d);
                }
                use_x!(*lhs);
            } else if op.is_unary() {
                def_x!(*dst);
                use_x!(*lhs);
            } else {
                // When an EarlyDef `tmp` scratch is present (e.g. `CmpGtU8`/`CmpLtU8`),
                // `dst` must ALSO be `EarlyDef` so Wimmer enforces `dst != tmp`!
                if tmp.is_some() {
                    early_def_x!(*dst);
                } else {
                    def_x!(*dst);
                }
                use_x!(*lhs);
                if let Some(mem) = rhs_mem {
                    use_mem!(mem);
                } else {
                    use_x!(*rhs);
                }
                if let Some(t) = tmp {
                    early_def_x!(*t);
                }
            }
            (0, NO_CLOBBER)
        }
        MInst::CmpRR { lhs, rhs, .. } | MInst::Bt { lhs, rhs, .. } => {
            use_r!(*lhs);
            use_r!(*rhs);
            (0, NO_CLOBBER)
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            use_r!(*lhs);
            (0, NO_CLOBBER)
        }
        MInst::CmpRM { reg, mem, .. } | MInst::TestRM { reg, mem, .. } => {
            use_r!(*reg);
            use_mem!(mem);
            (0, NO_CLOBBER)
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
            let flags = if op.is_bitmask() {
                if let Some(d) = bitmask_dst {
                    def!(*d);
                }
                use_x!(*lhs);
                if let Some(t1) = tmp1 {
                    early_def_x!(*t1);
                }
                0
            } else if op.is_unary() {
                def_x!(*dst);
                use_x!(*lhs);
                INST_REUSE_HINT
            } else {
                let strict_early =
                    simd128_needs_strict_early_def(*op) || tmp1.is_some() || tmp2.is_some();
                let tied = !strict_early && simd128_uses_tied_def(*op, use_vex_128);
                if strict_early {
                    early_def_x!(*dst);
                } else if tied {
                    tied_def_x!(*dst, 1);
                } else {
                    def_x!(*dst);
                }
                use_x!(*lhs);
                use_x!(*rhs);
                if let Some(a0) = aux_xmm0 {
                    use_x!(*a0);
                }
                if let Some(t1) = tmp1 {
                    early_def_x!(*t1);
                }
                if let Some(t2) = tmp2 {
                    early_def_x!(*t2);
                }
                if strict_early || tied || use_vex_128 {
                    0
                } else if simd128_is_commutative(*op) {
                    INST_REUSE_HINT | INST_REUSE_COMMUTES
                } else {
                    INST_REUSE_HINT
                }
            };
            (flags, NO_CLOBBER)
        }
        MInst::JumpTable { idx, tmp, .. } => {
            early_def!(*tmp);
            use_r!(*idx);
            (0, NO_CLOBBER)
        }
        MInst::CallDirect {
            symbol,
            args,
            ret,
            ret2,
            xmm_args,
            xmm_rets,
            has_wide_vec_arg,
            varargs_al,
            preserve_most,
            extra_rets,
            ..
        } => {
            for &a in args {
                use_r!(a);
            }
            for &(_, x) in xmm_args {
                use_x!(x);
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
            for &(_, r) in extra_rets {
                def!(r);
            }
            for &(_, x) in xmm_rets {
                def_x!(x);
            }
            let clobber = if is_final_diverging_call {
                NO_CLOBBER
            } else if let Some(mask) = callee_ipra.and_then(|m| m.get(symbol)) {
                let mut eff_mask = *mask;
                // Soundness: when the caller itself emits `vzeroupper` before a non-wide-vec
                // call (`encode/inst.rs`), the upper bits of ALL live YMM/ZMM registers are
                // zeroed, so every Bank-1 register must be clobbered across the call!
                if use_vex_128 && !*has_wide_vec_arg {
                    eff_mask.xmm_mask = 0xFFFF;
                }
                let set = ipra_mask_to_wimmer_clobber_set(eff_mask);
                if set.is_empty() {
                    NO_CLOBBER
                } else {
                    ra.add_clobber_set(set)
                }
            } else if *preserve_most {
                cold_preserve_most_clobber_id
            } else {
                call_clobber_id
            };
            (0, clobber)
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
            use_r!(*target);
            for &a in args {
                use_r!(a);
            }
            for &(_, x) in xmm_args {
                use_x!(x);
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
            for &(_, x) in xmm_rets {
                def_x!(x);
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
            args,
            xmm_args,
            varargs_al,
            ..
        } => {
            for &a in args {
                use_r!(a);
            }
            for &(_, x) in xmm_args {
                use_x!(x);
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
        MInst::Ret { ret_regs, ret_xmms } => {
            for &pr in ret_regs {
                use_r!(Reg::Phys(pr));
            }
            for &xr in ret_xmms {
                use_x!(XmmOperand::Phys(xr));
            }
            (0, NO_CLOBBER)
        }
        MInst::ParallelCopy(_) | MInst::ParallelCopyXmm(_) => {
            unreachable!("ParallelCopy/ParallelCopyXmm must be eliminated before Wimmer")
        }
        MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::MFence
        | MInst::VZeroUpper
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
    macro_rules! take_x {
        ($x:expr) => {{
            let xr = XmmReg(from_wxmm(allocs[k]));
            k += 1;
            *$x = XmmOperand::Phys(xr);
        }};
    }
    macro_rules! skip_op {
        () => {{
            k += 1;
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
        | MInst::Movsx { dst, src, .. }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. } => {
            take!(dst);
            take!(src);
        }
        MInst::MovXmm { dst, src } => {
            take_x!(dst);
            take_x!(src);
        }
        MInst::ZeroXmm { dst } => {
            take_x!(dst);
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
        MInst::AluRI { dst, lhs, .. }
        | MInst::AddCarryImm { dst, lhs, .. }
        | MInst::AdcRI { dst, lhs, .. } => {
            take!(dst);
            take!(lhs);
        }
        MInst::ShrdImm { dst, lo, hi, .. } => {
            take!(dst);
            take!(lo);
            take!(hi);
        }
        MInst::ShrdCl { dst, lo, hi, cnt } => {
            take!(dst);
            take!(lo);
            take!(hi);
            take!(cnt);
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
        MInst::DivRem {
            dst_q,
            dst_r,
            lhs,
            rhs,
            ..
        } => {
            take!(dst_q);
            take!(dst_r);
            take!(lhs);
            take!(rhs);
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
        | MInst::LeaSymbol { dst, .. } | MInst::LeaTable { dst, .. }
        | MInst::SlotAddr { dst, .. } => {
            take!(dst);
        }
        MInst::MovFromXmm { dst, xmm, .. } => {
            take!(dst);
            take_x!(xmm);
        }
        MInst::MovHiFromXmm { dst, xmm, tmp } => {
            take!(dst);
            take_x!(xmm);
            take_x!(tmp);
        }
        MInst::MovToXmm { xmm, src, .. } => {
            take_x!(xmm);
            take!(src);
        }
        MInst::MovHiToXmm { dst, lo, src, tmp } => {
            take_x!(dst);
            take_x!(lo);
            take!(src);
            take_x!(tmp);
        }
        MInst::FloatCmpXmm { dst, lhs, rhs, .. } => {
            take!(dst);
            take_x!(lhs);
            take_x!(rhs);
        }
        MInst::FloatBinOpXmm { dst, lhs, rhs, .. } => {
            take_x!(dst);
            take_x!(lhs);
            take_x!(rhs);
        }
        MInst::FloatToFloatXmm { dst, src, .. } => {
            take_x!(dst);
            take_x!(src);
        }
        MInst::IntToFloatXmm {
            dst, src, tmp_gpr, ..
        } => {
            take_x!(dst);
            take!(src);
            if let Some(t) = tmp_gpr {
                take!(t);
            }
        }
        MInst::FloatToIntXmm {
            dst,
            src,
            tmp_xmm1,
            tmp_xmm2,
            ..
        } => {
            take!(dst);
            take_x!(src);
            if let Some(t1) = tmp_xmm1 {
                take_x!(t1);
            }
            if let Some(t2) = tmp_xmm2 {
                take_x!(t2);
            }
        }
        MInst::FloatUnaryXmm {
            op, dst, lhs, rhs, ..
        } => {
            take_x!(dst);
            take_x!(lhs);
            if *op != kfrc_body::FloatIntrinsic::Sqrt
                && let Some(r) = rhs
            {
                take_x!(r);
            }
        }
        MInst::Load { dst, mem, .. }
        | MInst::LoadSx { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. }
        | MInst::Lea { dst, mem } => {
            take!(dst);
            take_mem!(mem);
        }
        MInst::Store { mem, src, .. }
        | MInst::AtomicStore { mem, src, .. }
        | MInst::AluMR { mem, src, .. } => {
            take_mem!(mem);
            take!(src);
        }
        MInst::LoadFloat { dst, mem, .. } => {
            take_x!(dst);
            take_mem!(mem);
        }
        MInst::StoreFloat { src, mem, .. } => {
            take_x!(src);
            take_mem!(mem);
        }
        MInst::LoadXmm128 { xmm, mem } | MInst::LoadXmmInt { xmm, mem, .. } => {
            take_x!(xmm);
            take_mem!(mem);
        }
        MInst::StoreXmm128 { mem, xmm } => {
            take_mem!(mem);
            take_x!(xmm);
        }
        MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } | MInst::TestMI { mem, .. }
        | MInst::AluMI { mem, .. } => {
            take_mem!(mem);
        }
        MInst::AluRM { dst, lhs, mem, .. } => {
            take!(dst);
            take!(lhs);
            take_mem!(mem);
        }
        MInst::ZeroVecWide { dst, .. } => {
            take_x!(dst);
        }
        MInst::LoadVecWide { reg, mem, .. } => {
            take_x!(reg);
            take_mem!(mem);
        }
        MInst::StoreVecWide { mem, reg, .. } => {
            take_mem!(mem);
            take_x!(reg);
        }
        MInst::MovVecWide { dst, src, .. } => {
            take_x!(dst);
            take_x!(src);
        }
        MInst::BroadcastVecWide { dst, src, .. } => {
            take_x!(dst);
            take!(src);
        }
        MInst::Vpternlogq512 {
            dst,
            src1,
            src2,
            src3,
            src3_mem,
            ..
        } => {
            take_x!(dst);
            take_x!(src1);
            take_x!(src2);
            if let Some(mem) = src3_mem {
                take_mem!(mem);
                *src3 = *src2;
            } else {
                take_x!(src3);
            }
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
                    take!(d);
                }
                take_x!(lhs);
                *dst = *lhs;
                *rhs = *lhs;
            } else if op.is_unary() {
                take_x!(dst);
                take_x!(lhs);
                *rhs = *lhs;
            } else {
                take_x!(dst);
                take_x!(lhs);
                if let Some(mem) = rhs_mem {
                    take_mem!(mem);
                    *rhs = *lhs;
                } else {
                    take_x!(rhs);
                }
                if let Some(t) = tmp {
                    take_x!(t);
                }
            }
        }
        MInst::CmpRR { lhs, rhs, .. } | MInst::Bt { lhs, rhs, .. } => {
            take!(lhs);
            take!(rhs);
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            take!(lhs);
        }
        MInst::CmpRM { reg, mem, .. } | MInst::TestRM { reg, mem, .. } => {
            take!(reg);
            take_mem!(mem);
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
                    take!(d);
                }
                take_x!(lhs);
                *dst = *lhs;
                *rhs = *lhs;
                if let Some(t1) = tmp1 {
                    take_x!(t1);
                }
            } else if op.is_unary() {
                take_x!(dst);
                take_x!(lhs);
                *rhs = *lhs;
            } else {
                take_x!(dst);
                take_x!(lhs);
                take_x!(rhs);
                if let Some(a0) = aux_xmm0 {
                    take_x!(a0);
                }
                if let Some(t1) = tmp1 {
                    take_x!(t1);
                }
                if let Some(t2) = tmp2 {
                    take_x!(t2);
                }
            }
        }
        MInst::JumpTable { idx, tmp, .. } => {
            take!(tmp);
            take!(idx);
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
            for a in args {
                take!(a);
            }
            for (_, x) in xmm_args {
                take_x!(x);
            }
            if varargs_al.is_some() {
                skip_op!();
            }
            if let Some(r) = ret {
                take!(r);
            }
            if let Some(r2) = ret2 {
                take!(r2);
            }
            for (_, r) in extra_rets {
                take!(r);
            }
            for (_, x) in xmm_rets {
                take_x!(x);
            }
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
            take!(target);
            for a in args {
                take!(a);
            }
            for (_, x) in xmm_args {
                take_x!(x);
            }
            if varargs_al.is_some() {
                skip_op!();
            }
            if let Some(r) = ret {
                take!(r);
            }
            if let Some(r2) = ret2 {
                take!(r2);
            }
            for (_, x) in xmm_rets {
                take_x!(x);
            }
        }
        MInst::TailCallDirect {
            args,
            xmm_args,
            varargs_al,
            ..
        } => {
            for a in args {
                take!(a);
            }
            for (_, x) in xmm_args {
                take_x!(x);
            }
            if varargs_al.is_some() {
                skip_op!();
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
        MInst::Ret { ret_regs, ret_xmms } => {
            k += ret_regs.len() + ret_xmms.len();
        }
        MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::MFence
        | MInst::VZeroUpper
        | MInst::Trap => {}
        MInst::ParallelCopy(_) | MInst::ParallelCopyXmm(_) => unreachable!(),
    }
    let _ = k;
}

pub(crate) fn visit_inst_uses(inst: &MInst, f: impl FnMut(Reg)) {
    inst.for_each_use_reg(f);
}

pub(crate) fn visit_inst_defs(inst: &MInst, f: impl FnMut(Reg)) {
    inst.for_each_def_reg(f);
}

pub(crate) fn visit_inst_uses_xmm(inst: &MInst, f: impl FnMut(XmmOperand)) {
    inst.for_each_use_xmm(f);
}

pub(crate) fn visit_inst_defs_xmm(inst: &MInst, f: impl FnMut(XmmOperand)) {
    inst.for_each_def_xmm(f);
}

pub(crate) fn rewrite_inst_uses(inst: &mut MInst, mut f: impl FnMut(&mut Reg)) {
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
        | MInst::Movsx { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. }
        | MInst::RotateImm { src, .. }
        | MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::IntToFloatXmm { src, .. }
        | MInst::BroadcastVecWide { src, .. } => f(src),
        MInst::RotateCl { src, cnt, .. } => {
            f(src);
            f(cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::DivRem { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } | MInst::Bt { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            f(lo);
            f(hi);
        }
        MInst::ShrdCl { lo, hi, cnt, .. } => {
            f(lo);
            f(hi);
            f(cnt);
        }
        MInst::AluRI { lhs, .. }
        | MInst::AddCarryImm { lhs, .. }
        | MInst::AdcRI { lhs, .. }
        | MInst::CmpRI { lhs, .. }
        | MInst::TestRI { lhs, .. } => f(lhs),
        MInst::CMov { src, fallback, .. } => {
            f(src);
            f(fallback);
        }
        MInst::JumpTable { idx, .. } => f(idx),
        MInst::Load { mem, .. }
        | MInst::LoadSx { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } | MInst::TestMI { mem, .. }
        | MInst::AluMI { mem, .. }
        | MInst::LoadFloat { mem, .. }
        | MInst::StoreFloat { mem, .. }
        | MInst::LoadXmm128 { mem, .. } | MInst::LoadXmmInt { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. } => mem_f!(mem),
        MInst::CmpRM { reg, mem, .. } | MInst::TestRM { reg, mem, .. } => {
            f(reg);
            mem_f!(mem);
        }
        MInst::AluRM { lhs, mem, .. } => {
            f(lhs);
            mem_f!(mem);
        }
        MInst::Store { mem, src, .. }
        | MInst::AtomicStore { mem, src, .. }
        | MInst::AluMR { mem, src, .. } => {
            mem_f!(mem);
            f(src);
        }
        MInst::SimdWideXmm { rhs_mem, .. } => {
            if let Some(mem) = rhs_mem {
                mem_f!(mem);
            }
        }
        MInst::Vpternlogq512 { src3_mem, .. } => {
            if let Some(mem) = src3_mem {
                mem_f!(mem);
            }
        }
        MInst::CallDirect {
            args, stack_args, ..
        } => {
            for a in args {
                f(a);
            }
            for sa in stack_args {
                match sa {
                    CallStackArg::Gpr { val, .. } => f(val),
                    CallStackArg::ByVal { src_ptr, .. } => f(src_ptr),
                    CallStackArg::Vec { .. } => {}
                }
            }
        }
        MInst::TailCallDirect { args, .. } => {
            for a in args {
                f(a);
            }
        }
        MInst::CallIndirect {
            target,
            args,
            stack_args,
            ..
        } => {
            f(target);
            for a in args {
                f(a);
            }
            for sa in stack_args {
                match sa {
                    CallStackArg::Gpr { val, .. } => f(val),
                    CallStackArg::ByVal { src_ptr, .. } => f(src_ptr),
                    CallStackArg::Vec { .. } => {}
                }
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

pub(crate) fn rewrite_inst_defs(inst: &mut MInst, mut f: impl FnMut(&mut Reg)) {
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. } | MInst::LeaTable { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::Movsx { dst, .. }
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
        | MInst::ShrdCl { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::AddCarryImm { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::LoadSx { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatToIntXmm { dst, .. } => f(dst),
        MInst::IntToFloatXmm { tmp_gpr, .. } => {
            if let Some(t) = tmp_gpr {
                f(t);
            }
        }
        MInst::JumpTable { tmp, .. } => f(tmp),
        MInst::DivRem { dst_q, dst_r, .. } => {
            f(dst_q);
            f(dst_r);
        }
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
        MInst::CallDirect {
            ret,
            ret2,
            extra_rets,
            ..
        } => {
            if let Some(r) = ret {
                f(r);
            }
            if let Some(r2) = ret2 {
                f(r2);
            }
            for (_, r) in extra_rets {
                f(r);
            }
        }
        MInst::CallIndirect { ret, ret2, .. } => {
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

pub(crate) fn rewrite_inst_uses_xmm(inst: &mut MInst, mut f: impl FnMut(&mut XmmOperand)) {
    match inst {
        MInst::MovHiToXmm { lo, .. } => f(lo),
        MInst::MovFromXmm { xmm, .. }
        | MInst::MovHiFromXmm { xmm, .. }
        | MInst::StoreXmm128 { xmm, .. } => f(xmm),
        MInst::MovXmm { src, .. }
        | MInst::StoreFloat { src, .. }
        | MInst::FloatToFloatXmm { src, .. }
        | MInst::FloatToIntXmm { src, .. } => f(src),
        MInst::FloatBinOpXmm { lhs, rhs, .. } | MInst::FloatCmpXmm { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        MInst::FloatUnaryXmm { lhs, rhs, .. } => {
            f(lhs);
            if let Some(r) = rhs {
                f(r);
            }
        }
        MInst::Simd128Xmm {
            op,
            lhs,
            rhs,
            aux_xmm0,
            ..
        } => {
            f(lhs);
            if !op.is_unary() && !op.is_bitmask() {
                f(rhs);
            }
            if let Some(a0) = aux_xmm0 {
                f(a0);
            }
        }
        MInst::StoreVecWide { reg, .. } => f(reg),
        MInst::MovVecWide { src, .. } => f(src),
        MInst::SimdWideXmm {
            op,
            lhs,
            rhs,
            rhs_mem,
            ..
        } => {
            f(lhs);
            if !op.is_unary() && !op.is_bitmask() && rhs_mem.is_none() {
                f(rhs);
            }
        }
        MInst::Vpternlogq512 {
            src1,
            src2,
            src3,
            src3_mem,
            ..
        } => {
            f(src1);
            f(src2);
            if src3_mem.is_none() {
                f(src3);
            }
        }
        MInst::CallDirect {
            xmm_args,
            stack_args,
            ..
        }
        | MInst::CallIndirect {
            xmm_args,
            stack_args,
            ..
        } => {
            for (_, x) in xmm_args {
                f(x);
            }
            for sa in stack_args {
                if let CallStackArg::Vec { val, .. } = sa {
                    f(val);
                }
            }
        }
        MInst::TailCallDirect { xmm_args, .. } => {
            for (_, x) in xmm_args {
                f(x);
            }
        }
        MInst::ParallelCopyXmm(pairs) => {
            for (_, s) in pairs {
                f(s);
            }
        }
        MInst::InlineAsmRendered(asm) => {
            for x in &mut asm.in_xmms {
                if let MAsmXmmIn::FromXmm { src, .. } = x {
                    f(src);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn rewrite_inst_defs_xmm(inst: &mut MInst, mut f: impl FnMut(&mut XmmOperand)) {
    match inst {
        MInst::ZeroXmm { dst }
        | MInst::ZeroVecWide { dst, .. }
        | MInst::MovXmm { dst, .. }
        | MInst::MovVecWide { dst, .. }
        | MInst::BroadcastVecWide { dst, .. }
        | MInst::LoadFloat { dst, .. }
        | MInst::FloatBinOpXmm { dst, .. }
        | MInst::FloatToFloatXmm { dst, .. }
        | MInst::IntToFloatXmm { dst, .. }
        | MInst::FloatUnaryXmm { dst, .. } => f(dst),
        MInst::MovToXmm { xmm, .. } | MInst::LoadXmm128 { xmm, .. } | MInst::LoadXmmInt { xmm, .. } => f(xmm),
        MInst::LoadVecWide { reg, .. } => f(reg),
        MInst::MovHiToXmm { dst, tmp, .. } => {
            f(dst);
            f(tmp);
        }
        MInst::MovHiFromXmm { tmp, .. } => f(tmp),
        MInst::FloatToIntXmm {
            tmp_xmm1,
            tmp_xmm2,
            ..
        } => {
            if let Some(t1) = tmp_xmm1 {
                f(t1);
            }
            if let Some(t2) = tmp_xmm2 {
                f(t2);
            }
        }
        MInst::Simd128Xmm {
            op,
            dst,
            tmp1,
            tmp2,
            ..
        } => {
            if !op.is_bitmask() {
                f(dst);
            }
            if let Some(t1) = tmp1 {
                f(t1);
            }
            if let Some(t2) = tmp2 {
                f(t2);
            }
        }
        MInst::SimdWideXmm { op, dst, tmp, .. } => {
            if !op.is_bitmask() {
                f(dst);
            }
            if let Some(t) = tmp {
                f(t);
            }
        }
        MInst::Vpternlogq512 { dst, .. } => f(dst),
        MInst::CallDirect { xmm_rets, .. } | MInst::CallIndirect { xmm_rets, .. } => {
            for (_, x) in xmm_rets {
                f(x);
            }
        }
        MInst::ParallelCopyXmm(pairs) => {
            for (d, _) in pairs {
                f(d);
            }
        }
        _ => {}
    }
}
