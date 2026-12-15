//! Pass 2: Provable zero-extended 32-bit register narrowing (`movq` -> `movl`,
//! `testq`/`cmpq` -> `testl`/`cmpl`, `cmovq` -> `cmovl`) and redundant `test` elision.

use super::super::*;

pub(super) fn run_zext32_pass(insts: &mut Vec<MInst>) {
    // Pass 2: Provable zero-extended 32-bit register narrowing (`movq` -> 2B `movl`,
    // `testq`/`cmpq` -> 2B `testl`/`cmpl`, `cmovq` -> 3B `cmovl`) + redundant `test reg, reg`
    // elision right after flag-setting `sub`/`and`/`or`/`xor`/`add`/`dec`/`inc`!
    let mut zext32: u16 = 0;
    let mut zext16: u16 = 0;
    let mut zext8: u16 = 0;
    let allow_narrow_and = !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra");
    let reg_bit = |r: Reg| -> Option<u16> {
        match r {
            Reg::Phys(p) => Some(1u16 << (p as u8)),
            Reg::Virt(_) => None,
        }
    };
    let is_z = |mask: u16, r: Reg| -> bool { reg_bit(r).is_some_and(|b| (mask & b) != 0) };
    let set_z = |mask: &mut u16, r: Reg, val: bool| {
        if let Some(b) = reg_bit(r) {
            if val {
                *mask |= b;
            } else {
                *mask &= !b;
            }
        }
    };
    let clear_narrow = |z8: &mut u16, z16: &mut u16, r: Reg| {
        if let Some(b) = reg_bit(r) {
            *z8 &= !b;
            *z16 &= !b;
        }
    };
    let caller_saved_mask: u16 = PReg::CALLER_SAVED_MASK;

    let mut narrowed = Vec::with_capacity(insts.len());
    let mut iter = insts.drain(..).peekable();
    while let Some(mut cur) = iter.next() {
        let next_cc = iter.peek().and_then(|ni| match *ni {
            MInst::Jcc { cc, .. } | MInst::SetCc { cc, .. } | MInst::CMov { cc, .. } => Some(cc),
            _ => None,
        });
        let next_is_eq_or_unsigned = next_cc.is_some_and(|cc| {
            matches!(
                cc,
                crate::isel::CondCode::E
                    | crate::isel::CondCode::Ne
                    | crate::isel::CondCode::B
                    | crate::isel::CondCode::Be
                    | crate::isel::CondCode::A
                    | crate::isel::CondCode::Ae
            )
        });
        let next_is_eq_only = next_cc.is_some_and(|cc| {
            matches!(
                cc,
                crate::isel::CondCode::E | crate::isel::CondCode::Ne
            )
        });
        // Elide redundant `CmpRI { lhs, imm: 0, is_32 }` right after a flag-setting ALU op on `lhs`
        // when the immediately following instruction ONLY tests ZF (`E`/`Ne`)!
        if let MInst::CmpRI { lhs, imm: 0, is_32 } = cur
            && next_is_eq_only
            && let Some(prev) = narrowed.last()
        {
            let flags_already_set = match *prev {
                MInst::AluRR {
                    op,
                    dst,
                    is_32: a32,
                    ..
                } => {
                    dst == lhs
                        && a32 == is_32
                        && matches!(
                            op,
                            crate::isel::AluOp::Sub
                                | crate::isel::AluOp::And
                                | crate::isel::AluOp::Or
                                | crate::isel::AluOp::Xor
                        )
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs: alhs,
                    imm,
                    is_32: a32,
                } => {
                    let eff_32 = a32 || (op == crate::isel::AluOp::And && imm >= 0);
                    dst == lhs
                        && dst == alhs
                        && eff_32 == is_32
                        && matches!(
                            op,
                            crate::isel::AluOp::Add
                                | crate::isel::AluOp::Sub
                                | crate::isel::AluOp::And
                                | crate::isel::AluOp::Or
                                | crate::isel::AluOp::Xor
                        )
                }
                _ => false,
            };
            if flags_already_set {
                continue;
            }
        }

        let next_reads_flags = iter.peek().is_none_or(|ni| {
            matches!(
                ni,
                MInst::Jcc { .. }
                    | MInst::SetCc { .. }
                    | MInst::CMov { .. }
                    | MInst::AdcRR { .. }
                    | MInst::AdcRI { .. }
                    | MInst::InlineAsm { .. }
                    | MInst::InlineAsmRendered(_)
            )
        });
        // Wave 6C (`wave6_algebra`): Elide redundant `and $0xff, %r` / `and $0xffff, %r` when
        // `%r` is already provably zero-extended from 8 or 16 bits (`movzbl`, `movzwl`, `setcc`,
        // `pmovmskb`, small imm, or prior mask) and the following instruction does not read flags!
        if allow_narrow_and
            && !next_reads_flags
            && let MInst::AluRI {
                op: crate::isel::AluOp::And,
                dst,
                lhs,
                imm,
                ..
            } = cur
            && dst == lhs
            && ((imm == 0xff && is_z(zext8, dst))
                || (imm == 0xffff && (is_z(zext8, dst) || is_z(zext16, dst))))
        {
            continue;
        }

        // Conservatively clear `zext8`/`zext16` on any register modified by `cur`, then
        // re-assert them below for the narrow-producing instructions.
        match &cur {
            MInst::Mov { dst, src } | MInst::Mov32 { dst, src } => {
                let s8 = is_z(zext8, *src);
                let s16 = is_z(zext16, *src);
                set_z(&mut zext8, *dst, s8);
                set_z(&mut zext16, *dst, s16);
            }
            MInst::MovImm { dst, imm } => {
                set_z(&mut zext8, *dst, *imm >= 0 && *imm <= 0xff);
                set_z(&mut zext16, *dst, *imm >= 0 && *imm <= 0xffff);
            }
            MInst::Load { dst, bytes, .. } | MInst::AtomicLoad { dst, bytes, .. } => {
                set_z(&mut zext8, *dst, *bytes == 1);
                set_z(&mut zext16, *dst, *bytes <= 2);
            }
            MInst::SetCc { dst, .. } => {
                set_z(&mut zext8, *dst, true);
                set_z(&mut zext16, *dst, true);
            }
            MInst::AluRI {
                op: crate::isel::AluOp::And,
                dst,
                imm,
                ..
            } => {
                set_z(&mut zext8, *dst, *imm >= 0 && *imm <= 0xff);
                set_z(&mut zext16, *dst, *imm >= 0 && *imm <= 0xffff);
            }
            MInst::Simd128Xmm {
                op, bitmask_dst, ..
            } => {
                clear_narrow(&mut zext8, &mut zext16, Reg::Phys(PReg::R11));
                if let Some(dst) = bitmask_dst {
                    let is_16 = matches!(
                        op,
                        kfrc_body::Simd128Op::Bitmask8 | kfrc_body::Simd128Op::Bitmask16
                    );
                    set_z(&mut zext8, *dst, false);
                    set_z(&mut zext16, *dst, is_16);
                }
            }
            MInst::Store { .. }
            | MInst::StoreImm { .. }
            | MInst::StoreFloat { .. }
            | MInst::StoreXmm128 { .. }
            | MInst::StoreVecWide { .. }
            | MInst::CmpRR { .. }
            | MInst::CmpRI { .. }
            | MInst::TestRI { .. }
            | MInst::Jcc { .. }
            | MInst::Jmp { .. }
            | MInst::Ret { .. } => {}
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                zext8 &= !caller_saved_mask;
                zext16 &= !caller_saved_mask;
            }
            _ => {
                // Clear all narrow tracking for any other GPR-writing/clobbering op (sound & cheap).
                zext8 = 0;
                zext16 = 0;
            }
        }

        match &mut cur {
            MInst::Mov { dst, src } => {
                if is_z(zext32, *src) {
                    let (d, s) = (*dst, *src);
                    set_z(&mut zext32, d, true);
                    narrowed.push(MInst::Mov32 { dst: d, src: s });
                    continue;
                }
                set_z(&mut zext32, *dst, false);
            }
            MInst::Mov32 { dst, src } => {
                if dst == src && is_z(zext32, *src) {
                    continue;
                }
                set_z(&mut zext32, *dst, true);
            }
            MInst::MovImm { dst, imm } => {
                let z = *imm >= 0 && *imm <= u32::MAX as i64;
                set_z(&mut zext32, *dst, z);
            }
            MInst::Load { dst, bytes, .. } | MInst::AtomicLoad { dst, bytes, .. } => {
                set_z(&mut zext32, *dst, *bytes <= 4);
            }
            MInst::SetCc { dst, .. } => {
                set_z(&mut zext32, *dst, true);
            }
            MInst::AluRR {
                op,
                dst,
                lhs,
                rhs,
                is_32,
            } => {
                if !*is_32
                    && matches!(
                        op,
                        crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    )
                    && is_z(zext32, *lhs)
                    && is_z(zext32, *rhs)
                {
                    *is_32 = true;
                }
                if matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar) {
                    set_z(&mut zext32, Reg::Phys(PReg::Rcx), false);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::AluRI {
                op,
                dst,
                lhs,
                imm,
                is_32,
            } => {
                if !*is_32
                    && *imm >= 0
                    && matches!(
                        op,
                        crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    )
                    && is_z(zext32, *lhs)
                {
                    *is_32 = true;
                }
                let eff_z = *is_32 || (*op == crate::isel::AluOp::And && *imm >= 0);
                set_z(&mut zext32, *dst, eff_z);
            }
            MInst::AluRM { dst, bytes, .. } => set_z(&mut zext32, *dst, *bytes == 4),
            MInst::UnaryNeg { dst, is_32, .. }
            | MInst::UnaryNot { dst, is_32, .. } => {
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::CMov {
                dst,
                src,
                fallback,
                is_32,
                ..
            } => {
                if !*is_32 && is_z(zext32, *src) && is_z(zext32, *fallback) {
                    *is_32 = true;
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::CmpRR { lhs, rhs, is_32 } => {
                if !*is_32 && next_is_eq_or_unsigned && is_z(zext32, *lhs) && is_z(zext32, *rhs) {
                    *is_32 = true;
                }
            }
            MInst::CmpRI { lhs, imm, is_32 } => {
                if !*is_32 && *imm >= 0 && next_is_eq_or_unsigned && is_z(zext32, *lhs) {
                    *is_32 = true;
                }
            }
            MInst::Lea { dst, .. }
            | MInst::LeaSymbol { dst, .. } | MInst::LeaTable { dst, .. }
            | MInst::SlotAddr { dst, .. }
            | MInst::LoadSx { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::Div { dst, is_32, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::DivRem {
                dst_q,
                dst_r,
                is_32,
                ..
            } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst_q, *is_32);
                set_z(&mut zext32, *dst_r, *is_32);
            }
            MInst::MulHi { dst, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, false);
            }
            MInst::MulWide { dst_lo, dst_hi, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst_lo, false);
                set_z(&mut zext32, *dst_hi, false);
            }
            MInst::BitOp { dst, .. } => {
                set_z(&mut zext32, *dst, true);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::Bswap { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::RotateImm { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
            }
            MInst::RotateCl { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
                set_z(&mut zext32, Reg::Phys(PReg::Rcx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::AluOverflow {
                dst,
                ovf,
                is_32,
                ..
            } => {
                set_z(&mut zext32, *dst, *is_32);
                set_z(&mut zext32, *ovf, true);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::ShrdImm { dst, .. } | MInst::ShrdCl { dst, .. } => {
                set_z(&mut zext32, *dst, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::AddCarry { dst_lo, carry, .. } => {
                set_z(&mut zext32, *dst_lo, false);
                if let Some(c) = carry {
                    set_z(&mut zext32, *c, true);
                }
            }
            MInst::AddCarryImm { dst, .. }
            | MInst::AdcRR { dst, .. }
            | MInst::AdcRI { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::InlineAsm {
                outputs, clobbers, ..
            } => {
                for &mut (dst, pr) in outputs {
                    set_z(&mut zext32, dst, false);
                    set_z(&mut zext32, Reg::Phys(pr), false);
                }
                for &mut pr in clobbers {
                    set_z(&mut zext32, Reg::Phys(pr), false);
                }
            }
            MInst::InlineAsmRendered(_) => {
                zext32 = 0;
            }
            MInst::JumpTable { tmp, .. } => {
                set_z(&mut zext32, *tmp, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                zext32 &= !caller_saved_mask;
            }
            MInst::MovFromXmm { dst, is_f32, .. } => {
                set_z(&mut zext32, *dst, *is_f32);
            }
            MInst::Movsx { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::MovHiFromXmm { dst, .. } | MInst::FloatToIntXmm { dst, .. } => {
                set_z(&mut zext32, *dst, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::IntToFloatXmm { tmp_gpr, .. } => {
                if let Some(t) = tmp_gpr {
                    set_z(&mut zext32, *t, false);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::FloatCmpXmm { dst, .. } => {
                set_z(&mut zext32, *dst, true);
            }
            MInst::Simd128Xmm { bitmask_dst, .. }
            | MInst::SimdWideXmm { bitmask_dst, .. } => {
                if let Some(dst) = bitmask_dst {
                    set_z(&mut zext32, *dst, true);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            _ => {}
        }
        narrowed.push(cur);
    }
    drop(iter);
    *insts = narrowed;
}
