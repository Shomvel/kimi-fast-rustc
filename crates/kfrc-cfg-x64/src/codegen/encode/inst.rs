//! Per-instruction x86-64 machine-code emission (`emit_minst`).

use kfrc_body::{CodeRelocation, CodeRelocationKind};

use crate::mir::{AluOp, CondCode, MInst, MemOp, PReg, Reg, XmmOperand};

use super::super::encode_float::*;
use super::super::encode_gpr::*;
use super::super::encode_simd::*;
use super::EncodeCtx;
use super::frame::{EpilogueShareMode, SHARED_EPILOGUE_LABEL};

/// A high-byte MOVZX replaces a shift and a mask only if the mask
/// overwrites the entire temporary and nobody consumes its flags.
/// Any REX prefix would select SPL/BPL/SIL/DIL instead of AH/CH/DH/BH.
#[inline]
pub(super) fn emit_high_byte(bytes: &mut Vec<u8>, insts: &[MInst], live: &[bool]) -> bool {
    let [
        MInst::AluRI {
            op: AluOp::Shr | AluOp::Sar,
            dst: tmp,
            lhs: Reg::Phys(src),
            imm: 8,
            ..
        },
        MInst::AluRI {
            op: AluOp::And,
            dst: Reg::Phys(dst),
            lhs,
            imm: 255,
            ..
        },
        ..,
    ] = insts
    else {
        return false;
    };
    if *tmp != *lhs
        || *tmp != Reg::Phys(*dst)
        || live[1]
        || *src as u8 >= 4
        || *dst as u8 >= 8
        || *dst == PReg::Rsp
        || kfrc_cfg_ir::PassEnv::get().is_disabled("x64_mask_movzx")
    {
        return false;
    }
    bytes.extend_from_slice(&[0x0f, 0xb6, modrm(3, *dst as u8, 4 + *src as u8)]);
    true
}

/// Return the start of the final instruction if it can fuse with a
/// following branch. A single machine op can expand to a move and ALU,
/// or to a flag-preserving LEA/MOVZX with no fusion candidate.
pub(super) fn emit_minst(
    ctx: &mut EncodeCtx<'_>,
    bi: usize,
    is_cold_block: bool,
    insts: &[MInst],
    i: usize,
    flags_live: &[bool],
) -> Option<usize> {
    let mut fusion = None;
    let inst = &insts[i];
    let preserve_flags = flags_live[i];
    let mfunc = ctx.mfunc;
    let frame = ctx.frame;
    let use_vex_128 = frame.use_vex_128;
    let emit_vzeroupper = frame.emit_vzeroupper;
    let fast_no_epilogue_bi = frame.fast_no_epilogue_bi;
    let epilogue_share = frame.epilogue_share;
    let shared_ret_total = frame.shared_ret_total;
    let bytes = &mut ctx.bytes;
    let relocations = &mut ctx.relocations;
    let label_offsets = &mut ctx.label_offsets;
    let fixups = &mut ctx.fixups;
    let jump_tables = &mut ctx.jump_tables;
    let use_long_branch = &ctx.use_long_branch;

    if let Some(dst) = super::flags::setcc_zero_first(&insts[i..]) {
        emit_xor_r32_zero(bytes, dst);
    }

                match inst {
                MInst::MovImm { dst, imm } => {
                    let d = phys(*dst);
                                        if *imm == 0 && !preserve_flags {
                        // `xor r32, r32` (2-3 bytes, zero-extends to 64 bits & breaks dependency!)
                        emit_xor_r32_zero(bytes, d);
                    } else if *imm == -1 && is_cold_block && !preserve_flags {
                        // `or r64, -1` (4B vs 7B `mov r64, -1`): cold blocks only to avoid
                        // false output dependency on the previous value of `d` in hot code.
                        emit_alu_ri_w(bytes, true, 1, d, -1);
                    } else if is_cold_block
                        && let Ok(i8v) = i8::try_from(*imm)
                        && i8v != 0
                    {
                        // Stage S1: Cold small signed constant via `push imm8; pop reg` (3-4B vs 5-7B)!
                        // Preserves EFLAGS and sign-extends `imm8` to 64 bits.
                        bytes.push(0x6A);
                        bytes.push(i8v as u8);
                        emit_pop(bytes, d);
                    } else if *imm >= 0 && *imm <= u32::MAX as i64 {
                        // `mov r32, imm32` (5-6 bytes, zero-extends to 64 bits, preserves EFLAGS!)
                        emit_mov_r32_imm32(bytes, d, *imm as u32);
                    } else if let Ok(i32_val) = i32::try_from(*imm) {
                        // `mov r64, sign-extended imm32` (7 bytes)
                        emit_rex(bytes, true, 0, 0, d as u8);
                        bytes.push(0xC7);
                        bytes.push(modrm(3, 0, d as u8));
                        bytes.extend_from_slice(&i32_val.to_le_bytes());
                    } else {
                        // `movabs r64, imm64` (10 bytes)
                        emit_rex(bytes, true, 0, 0, d as u8);
                        bytes.push(0xB8 + ((d as u8) & 7));
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                }
                MInst::Mov { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    if d != s {
                        emit_mov_rr(bytes, d, s);
                    }
                }
                MInst::Mov32 { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    // Always emit `mov r32, r32` even when `d == s` so upper 32 bits are zero-extended!
                    emit_mov_rr_w(bytes, false, d, s);
                }
                MInst::Movsx { dst, src, src_bits } => {
                    let d = phys(*dst) as u8;
                    let s = phys(*src) as u8;
                    emit_rex(bytes, true, d, 0, s);
                    match *src_bits {
                        8 => bytes.extend_from_slice(&[0x0F, 0xBE]),
                        16 => bytes.extend_from_slice(&[0x0F, 0xBF]),
                        _ => bytes.push(0x63), // 32-bit `movslq` (`MOVSXD r64, r/m32`)
                    }
                    bytes.push(0xC0 | ((d & 7) << 3) | (s & 7));
                }
                MInst::AluRR {
                    op,
                    dst,
                    lhs,
                    rhs,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    let rex_w = !*is_32;
                    if matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar) {
                        // Variable shift uses CL (`rcx`); handle all aliasing among `(d, l, r, rcx, r11)`.
                        let sub = match op {
                            AluOp::Shl => 4,
                            AluOp::Shr => 5,
                            _ => 7,
                        };
                        let shift_dst = if l == PReg::Rcx {
                            if r == PReg::R11 {
                                // Swap `rcx` and `r11`: `xchg rcx, r11` (`49 87 cb`).
                                bytes.extend_from_slice(&[0x49, 0x87, 0xCB]);
                                PReg::R11
                            } else if d != PReg::Rcx && d != r {
                                emit_mov_rr_w(bytes, rex_w, d, PReg::Rcx);
                                if r != PReg::Rcx {
                                    emit_mov_rr_w(bytes, false, PReg::Rcx, r);
                                }
                                d
                            } else {
                                emit_mov_rr_w(bytes, rex_w, PReg::R11, PReg::Rcx);
                                if r != PReg::Rcx {
                                    emit_mov_rr_w(bytes, false, PReg::Rcx, r);
                                }
                                PReg::R11
                            }
                        } else {
                            if r != PReg::Rcx {
                                emit_mov_rr_w(bytes, false, PReg::Rcx, r);
                            }
                            let sd = if d == PReg::Rcx { PReg::R11 } else { d };
                            if sd != l {
                                emit_mov_rr_w(bytes, rex_w, sd, l);
                            }
                            sd
                        };
                        emit_rex(bytes, rex_w, 0, 0, shift_dst as u8);
                        bytes.push(0xD3);
                        bytes.push(modrm(3, sub, shift_dst as u8));
                        if shift_dst != d {
                            emit_mov_rr_w(bytes, rex_w, d, shift_dst);
                        }
                    } else if *op == AluOp::Add && d != l && d != r && l != PReg::Rsp && r != PReg::Rsp {
                        // Three-operand `lea d, [l + r]` (3-4B vs 5-6B `mov d, l; add d, r`)!
                        emit_mem_op(
                            bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp {
                                base: Reg::Phys(l),
                                index: Some((Reg::Phys(r), 1)),
                                disp: 0,
                            },
                        );
                    } else {
                        let is_comm = matches!(
                            op,
                            AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor | AluOp::Imul
                        );
                        // Handle `Sub` when `d == r && d != l` without using `R11` as a scratch
                        // (which previously clobbered `r` whenever `d == r == R11`!).
                        // `neg d; add d, l` computes `l - r (mod 2^W)` in 2 instructions with zero
                        // scratch clobber (works for `d == r == R11`, `l == R11`, and general regs).
                        if *op == AluOp::Sub && d == r && d != l {
                            emit_rex(bytes, rex_w, 0, 0, d as u8);
                            bytes.push(0xF7);
                            bytes.push(modrm(3, 3, d as u8)); // neg d
                            fusion = Some(bytes.len());
                            emit_alu_rr_w(bytes, rex_w, 0x01, d, l); // add d, l
                        } else {
                            // For commutative ops when `d == r && d != l`, execute `op d, l` directly
                            // (3 bytes instead of `mov r11, r; mov d, l; op d, r11` = 9 bytes!)!
                            let rhs_reg = if is_comm && d == r && d != l {
                                l
                            } else {
                                if d != l {
                                    emit_mov_rr_w(bytes, rex_w, d, l);
                                }
                                r
                            };
                            if matches!(op, AluOp::Add | AluOp::Sub | AluOp::And) {
                                fusion = Some(bytes.len());
                            }
                            match op {
                                AluOp::Add => emit_alu_rr_w(bytes, rex_w, 0x01, d, rhs_reg),
                                AluOp::Sub => emit_alu_rr_w(bytes, rex_w, 0x29, d, rhs_reg),
                                AluOp::And => emit_alu_rr_w(bytes, rex_w, 0x21, d, rhs_reg),
                                AluOp::Or => emit_alu_rr_w(bytes, rex_w, 0x09, d, rhs_reg),
                                AluOp::Xor => emit_alu_rr_w(bytes, rex_w, 0x31, d, rhs_reg),
                                AluOp::Imul => {
                                    emit_rex(bytes, rex_w, d as u8, 0, rhs_reg as u8);
                                    bytes.push(0x0F);
                                    bytes.push(0xAF);
                                    bytes.push(modrm(3, d as u8, rhs_reg as u8));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs,
                    imm,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    // Unsigned 32-bit `andl r32, imm` (with `imm >= 0`) zeroes upper 32 bits
                    // identically to 64-bit `andq`, dropping the 1-byte REX.W prefix!
                    let rex_w = if *op == AluOp::And && *imm >= 0 {
                        false
                    } else {
                        !*is_32
                    };
                    if *op == AluOp::And
                        && matches!(*imm, 0xff | 0xffff)
                        && !preserve_flags
                        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_mask_movzx")
                    {
                        // MOVZX to r32 clears the high half too, but unlike AND leaves EFLAGS intact.
                        let (dst, src) = (d as u8, l as u8);
                        let byte = *imm == 0xff;
                        if byte && dst < 8 && (4..8).contains(&src) {
                            // Without REX, SPL/BPL/SIL/DIL would read AH/CH/DH/BH.
                            bytes.push(0x40);
                        } else {
                            emit_rex(bytes, false, dst, 0, src);
                        }
                        let opcode = if byte { 0xB6 } else { 0xB7 };
                        bytes.extend_from_slice(&[0x0F, opcode, modrm(3, dst, src)]);
                    } else if *op == AluOp::Add && d != l && *imm != 0 {
                        // Three-operand `lea d, [l + imm]` (3-4B vs 6-10B `mov d, l; add d, imm`)!
                        emit_mem_op(
                            bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp::base_disp(Reg::Phys(l), *imm),
                        );
                    } else if *op == AluOp::Sub && d != l && *imm != i32::MIN && *imm != 0 {
                        // Three-operand `lea d, [l - imm]`!
                        emit_mem_op(
                            bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp::base_disp(Reg::Phys(l), -*imm),
                        );
                    } else if *op == AluOp::Shl && *imm == 1 && d != l && l != PReg::Rsp {
                        // Three-operand `lea d, [l + l]` (3-4B vs 5-6B `mov d, l; shl d, 1`)!
                        emit_mem_op(
                            bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp {
                                base: Reg::Phys(l),
                                index: Some((Reg::Phys(l), 1)),
                                disp: 0,
                            },
                        );
                    } else if *op == AluOp::Imul {
                        // Three-operand `imul d, l, imm32`!
                        emit_rex(bytes, rex_w, d as u8, 0, l as u8);
                        if let Ok(i8v) = i8::try_from(*imm) {
                            bytes.push(0x6B);
                            bytes.push(modrm(3, d as u8, l as u8));
                            bytes.push(i8v as u8);
                        } else {
                            bytes.push(0x69);
                            bytes.push(modrm(3, d as u8, l as u8));
                            bytes.extend_from_slice(&imm.to_le_bytes());
                        }
                    } else {
                        if d != l {
                            emit_mov_rr_w(bytes, rex_w, d, l);
                        }
                        if matches!(op, AluOp::Add | AluOp::Sub | AluOp::And) {
                            fusion = Some(bytes.len());
                        }
                        match op {
                            AluOp::Add if *imm == 1 => {
                                // `inc r32/r64` (2-3 bytes vs 3-4 bytes `add r, 1`)!
                                emit_rex(bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 0, d as u8));
                            }
                            AluOp::Add if *imm == -1 => {
                                // `dec r32/r64` (2-3 bytes vs 3-4 bytes `add r, -1`)!
                                emit_rex(bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 1, d as u8));
                            }
                            AluOp::Sub if *imm == 1 => {
                                // `dec r32/r64` (2-3 bytes vs 3-4 bytes `sub r, 1`)!
                                emit_rex(bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 1, d as u8));
                            }
                            AluOp::Sub if *imm == -1 => {
                                // `inc r32/r64` (2-3 bytes vs 3-4 bytes `sub r, -1`)!
                                emit_rex(bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 0, d as u8));
                            }
                            AluOp::Add => emit_alu_ri_w(bytes, rex_w, 0, d, *imm),
                            AluOp::Or => emit_alu_ri_w(bytes, rex_w, 1, d, *imm),
                            AluOp::And => emit_alu_ri_w(bytes, rex_w, 4, d, *imm),
                            AluOp::Sub => emit_alu_ri_w(bytes, rex_w, 5, d, *imm),
                            AluOp::Xor => emit_alu_ri_w(bytes, rex_w, 6, d, *imm),
                            AluOp::Shl | AluOp::Shr | AluOp::Sar => {
                                let sub = match op {
                                    AluOp::Shl => 4,
                                    AluOp::Shr => 5,
                                    _ => 7,
                                };
                                let sh = (*imm as u8) & if rex_w { 63 } else { 31 };
                                emit_rex(bytes, rex_w, 0, 0, d as u8);
                                if sh == 1 {
                                    // Dedicated 1-byte-shorter shift-by-1 opcode `D1`!
                                    bytes.push(0xD1);
                                    bytes.push(modrm(3, sub, d as u8));
                                } else {
                                    bytes.push(0xC1);
                                    bytes.push(modrm(3, sub, d as u8));
                                    bytes.push(sh);
                                }
                            }
                            AluOp::Imul => unreachable!(),
                        }
                    }
                }
                MInst::UnaryNeg { dst, src, is_32 } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let rex_w = !*is_32;
                    if d != s {
                        emit_mov_rr_w(bytes, rex_w, d, s);
                    }
                    emit_rex(bytes, rex_w, 0, 0, d as u8);
                    bytes.push(0xF7);
                    bytes.push(modrm(3, 3, d as u8));
                }
                MInst::UnaryNot { dst, src, is_32 } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let rex_w = !*is_32;
                    if d != s {
                        emit_mov_rr_w(bytes, rex_w, d, s);
                    }
                    emit_rex(bytes, rex_w, 0, 0, d as u8);
                    bytes.push(0xF7);
                    bytes.push(modrm(3, 2, d as u8));
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    // Move dividend into `rax` and divisor into `r11` safely without clobbering
                    // even when `l == r11` (spilled lhs) or `r == rax`!
                    if r == PReg::Rax && l == PReg::R11 {
                        // `xchg rax, r11` (`49 93`) — swaps without clobbering `r10`!
                        bytes.extend_from_slice(&[0x49, 0x93]);
                    } else if r == PReg::Rax {
                        emit_mov_rr(bytes, PReg::R11, PReg::Rax);
                        if l != PReg::Rax {
                            emit_mov_rr(bytes, PReg::Rax, l);
                        }
                    } else {
                        if l != PReg::Rax {
                            emit_mov_rr(bytes, PReg::Rax, l);
                        }
                        if r != PReg::R11 {
                            emit_mov_rr(bytes, PReg::R11, r);
                        }
                    }
                    let rex_w = !*is_32;
                    if *signed {
                        if *is_32 {
                            bytes.push(0x99); // cdq
                        } else {
                            bytes.extend_from_slice(&[0x48, 0x99]); // cqo
                        }
                        emit_rex(bytes, rex_w, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 7, PReg::R11 as u8)); // idiv r11d / r11
                    } else {
                        emit_xor_r32_zero(bytes, PReg::Rdx);
                        emit_rex(bytes, rex_w, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 6, PReg::R11 as u8)); // div r11d / r11
                    }
                    let res = if *is_rem { PReg::Rdx } else { PReg::Rax };
                    if d != res {
                        emit_mov_rr(bytes, d, res);
                    }
                }
                MInst::DivRem {
                    dst_q,
                    dst_r,
                    lhs,
                    rhs,
                    signed,
                    is_32,
                } => {
                    let dq = phys(*dst_q);
                    let dr = phys(*dst_r);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if r == PReg::Rax && l == PReg::R11 {
                        bytes.extend_from_slice(&[0x49, 0x93]);
                    } else if r == PReg::Rax {
                        emit_mov_rr(bytes, PReg::R11, PReg::Rax);
                        if l != PReg::Rax {
                            emit_mov_rr(bytes, PReg::Rax, l);
                        }
                    } else {
                        if l != PReg::Rax {
                            emit_mov_rr(bytes, PReg::Rax, l);
                        }
                        if r != PReg::R11 {
                            emit_mov_rr(bytes, PReg::R11, r);
                        }
                    }
                    let rex_w = !*is_32;
                    if *signed {
                        if *is_32 {
                            bytes.push(0x99); // cdq
                        } else {
                            bytes.extend_from_slice(&[0x48, 0x99]); // cqo
                        }
                        emit_rex(bytes, rex_w, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 7, PReg::R11 as u8)); // idiv r11d / r11
                    } else {
                        emit_xor_r32_zero(bytes, PReg::Rdx);
                        emit_rex(bytes, rex_w, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 6, PReg::R11 as u8)); // div r11d / r11
                    }
                    if dq == PReg::Rdx && dr == PReg::Rax {
                        // `xchg rax, rdx` (`48 92`)
                        bytes.extend_from_slice(&[0x48, 0x92]);
                    } else if dq == PReg::Rdx {
                        if dr != PReg::Rdx {
                            emit_mov_rr(bytes, dr, PReg::Rdx);
                        }
                        emit_mov_rr(bytes, dq, PReg::Rax);
                    } else {
                        if dq != PReg::Rax {
                            emit_mov_rr(bytes, dq, PReg::Rax);
                        }
                        if dr != PReg::Rdx {
                            emit_mov_rr(bytes, dr, PReg::Rdx);
                        }
                    }
                }
                MInst::Bt { lhs, rhs, is_32 } => {
                    let (bits, index) = (phys(*lhs) as u8, phys(*rhs) as u8);
                    emit_rex(bytes, !*is_32, index, 0, bits);
                    bytes.extend_from_slice(&[0x0f, 0xa3, modrm(3, index, bits)]);
                }
                MInst::CmpRR { lhs, rhs, is_32 } => {
                    fusion = Some(bytes.len());
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    emit_alu_rr_w(bytes, !*is_32, 0x39, l, r);
                }
                MInst::CmpRI { lhs, imm, is_32 } => {
                    fusion = Some(bytes.len());
                    let l = phys(*lhs);
                    let rex_w = !*is_32;
                    if *imm == 0 {
                        // `test r32/r64, r32/r64` (2-3 bytes, smaller & faster than `cmp r, 0`!)
                        emit_alu_rr_w(bytes, rex_w, 0x85, l, l);
                    } else if (128..=255).contains(imm)
                        && super::flags::can_compare_byte(insts, i, flags_live, *lhs)
                        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_cmp_byte")
                    {
                        // Values >= 128 otherwise need imm32 (83 /7 sign-extends its imm8).
                        if l == PReg::Rax {
                            bytes.extend_from_slice(&[0x3C, *imm as u8]);
                        } else {
                            let r = l as u8;
                            if r >= 4 {
                                bytes.push(0x40 | (r >> 3)); // SPL..DIL and R8B..R15B
                            }
                            bytes.extend_from_slice(&[0x80, modrm(3, 7, r), *imm as u8]);
                        }
                    } else {
                        emit_alu_ri_w(bytes, rex_w, 7, l, *imm);
                    }
                }
                MInst::TestRI { lhs, imm, is_32 } => {
                    fusion = Some(bytes.len());
                    let l = phys(*lhs);
                    if *imm >= 0 && *imm <= 255 {
                        // Compact 8-bit `testb $imm8, r8` (2B for `al`, 3-4B for other regs)!
                        if l == PReg::Rax {
                            bytes.push(0xA8);
                            bytes.push(*imm as u8);
                        } else {
                            if (l as u8) >= 4 {
                                bytes.push(0x40 | (((l as u8) >> 3) & 1));
                            }
                            bytes.push(0xF6);
                            bytes.push(modrm(3, 0, l as u8));
                            bytes.push(*imm as u8);
                        }
                    } else {
                        let rex_w = !*is_32 && *imm < 0;
                        emit_rex(bytes, rex_w, 0, 0, l as u8);
                        if l == PReg::Rax {
                            bytes.push(0xA9);
                        } else {
                            bytes.push(0xF7);
                            bytes.push(modrm(3, 0, l as u8));
                        }
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                }
                MInst::CmpRM {
                    reg,
                    mem,
                    mem_is_lhs,
                    bytes: w,
                } => {
                    fusion = Some(bytes.len());
                    let r = phys(*reg);
                    let opcode = if *mem_is_lhs { 0x39 } else { 0x3B };
                    emit_int_mem_reg(bytes, *w, opcode, r as u8, *mem);
                }
                MInst::TestRM { reg, mem, bytes: w } => {
                    fusion = Some(bytes.len());
                    emit_int_mem_reg(bytes,*w,0x85,phys(*reg) as u8,*mem);
                }
                MInst::TestMI { mem, imm, bytes: w } => {
                    if *w == 2 { bytes.push(0x66); }
                    emit_mem_op(bytes,*w==8,&[if *w==1 {0xf6} else {0xf7}],0,*mem);
                    bytes.extend_from_slice(&imm.to_le_bytes()[..usize::from((*w).min(4))]);
                }
                MInst::CmpMI { mem, imm, bytes: w } => {
                    emit_group1_mem_imm(bytes,*w,7,*mem,*imm);
                }
                MInst::AluRM {
                    op,
                    dst,
                    lhs,
                    mem,
                    bytes: w,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    if d != l {
                        emit_mov_rr_w(bytes, *w == 8, d, l);
                    }
                    let opcode = match op {
                        AluOp::Add => 0x03,
                        AluOp::Or => 0x0B,
                        AluOp::And => 0x23,
                        AluOp::Sub => 0x2B,
                        AluOp::Xor => 0x33,
                        _ => 0x03,
                    };
                    emit_int_mem_reg(bytes, *w, opcode, d as u8, *mem);
                }
                MInst::AluMI {
                    op,
                    mem,
                    imm,
                    bytes: w,
                } => {
                    let sub = match op {
                        AluOp::Add => 0u8,
                        AluOp::Or => 1,
                        AluOp::And => 4,
                        AluOp::Sub => 5,
                        AluOp::Xor => 6,
                        _ => 0,
                    };
                    emit_group1_mem_imm(bytes, *w, sub, *mem, *imm);
                }
                MInst::AluMR {
                    op,
                    mem,
                    src,
                    bytes: w,
                } => {
                    let s = phys(*src);
                    let opcode = match op {
                        AluOp::Add => 0x01u8,
                        AluOp::Or => 0x09,
                        AluOp::And => 0x21,
                        AluOp::Sub => 0x29,
                        AluOp::Xor => 0x31,
                        _ => 0x01,
                    };
                    emit_int_mem_reg(bytes,*w,opcode,s as u8,*mem);
                }
                MInst::SetCc { dst, cc } => {
                    if i > 0 && super::flags::setcc_zero_first(&insts[i - 1..]).is_some() {
                        emit_setcc_byte(bytes, phys(*dst), *cc);
                    } else {
                        emit_setcc_zext(bytes, phys(*dst), *cc);
                    }
                }
                MInst::CMov {
                    dst,
                    cc,
                    src,
                    fallback,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let fb = phys(*fallback);
                    let rex_w = !*is_32;
                    if d == s && d != fb {
                        // `d` already holds `src`; invert condition to move `fb` when `!cc`
                        // (1 instruction, zero `R11` clobber even if `fb == R11`!).
                        emit_rex(bytes, rex_w, d as u8, 0, fb as u8);
                        bytes.push(0x0F);
                        bytes.push(0x40 + cc_code(cc.invert()));
                        bytes.push(modrm(3, d as u8, fb as u8));
                    } else {
                        if d != fb {
                            emit_mov_rr_w(bytes, rex_w, d, fb);
                        }
                        emit_rex(bytes, rex_w, d as u8, 0, s as u8);
                        bytes.push(0x0F);
                        bytes.push(0x40 + cc_code(*cc));
                        bytes.push(modrm(3, d as u8, s as u8));
                    }
                }
                MInst::Load { dst, mem, bytes: w } | MInst::AtomicLoad { dst, mem, bytes: w } => {
                    let d = phys(*dst);
                    match *w {
                        1 => {
                            // `movzbl r32, byte [mem]` automatically zero-extends to 64 bits (no REX.W)!
                            emit_mem_op(bytes, false, &[0x0F, 0xB6], d as u8, *mem);
                        }
                        2 => {
                            // `movzwl r32, word [mem]` automatically zero-extends to 64 bits (no REX.W)!
                            emit_mem_op(bytes, false, &[0x0F, 0xB7], d as u8, *mem);
                        }
                        4 => {
                            emit_mem_op(bytes, false, &[0x8B], d as u8, *mem);
                        }
                        _ => {
                            emit_mem_op(bytes, true, &[0x8B], d as u8, *mem);
                        }
                    }
                }
                MInst::LoadSx {
                    dst,
                    mem,
                    src_bytes,
                } => {
                    let d = phys(*dst);
                    match *src_bytes {
                        1 => {
                            // `movsbq r64, byte ptr [mem]` (REX.W 0F BE /r)
                            emit_mem_op(bytes, true, &[0x0F, 0xBE], d as u8, *mem);
                        }
                        2 => {
                            // `movswq r64, word ptr [mem]` (REX.W 0F BF /r)
                            emit_mem_op(bytes, true, &[0x0F, 0xBF], d as u8, *mem);
                        }
                        _ => {
                            // `movslq r64, dword ptr [mem]` (REX.W 63 /r)
                            emit_mem_op(bytes, true, &[0x63], d as u8, *mem);
                        }
                    }
                }
                MInst::Store { mem, src, bytes: w }
                | MInst::AtomicStore {
                    mem,
                    src,
                    bytes: w,
                    ..
                } => {
                    let s = phys(*src);
                    match *w {
                        1 => {
                            // Force REX byte when `s` is `rsp/rbp/rsi/rdi` (4..=7) so `88 /r`
                            // encodes `spl/bpl/sil/dil`, never `ah/ch/dh/bh`!
                            emit_mem_op_byte(bytes, &[0x88], s as u8, *mem);
                        }
                        2 => {
                            bytes.push(0x66);
                            emit_mem_op(bytes, false, &[0x89], s as u8, *mem);
                        }
                        4 => {
                            emit_mem_op(bytes, false, &[0x89], s as u8, *mem);
                        }
                        _ => {
                            emit_mem_op(bytes, true, &[0x89], s as u8, *mem);
                        }
                    }
                    if matches!(inst, MInst::AtomicStore { seq_cst: true, .. }) {
                        bytes.extend_from_slice(&[0x0F, 0xAE, 0xF0]); // mfence
                    }
                }
                MInst::StoreImm {
                    mem,
                    imm,
                    bytes: w,
                } => match *w {
                    1 => {
                        emit_mem_op(bytes, false, &[0xC6], 0, *mem);
                        bytes.push(*imm as u8);
                    }
                    2 => {
                        bytes.push(0x66);
                        emit_mem_op(bytes, false, &[0xC7], 0, *mem);
                        bytes.extend_from_slice(&(*imm as i16).to_le_bytes());
                    }
                    4 => {
                        emit_mem_op(bytes, false, &[0xC7], 0, *mem);
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                    _ => {
                        emit_mem_op(bytes, true, &[0xC7], 0, *mem);
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                },
                MInst::Lea { dst, mem } => {
                    let d = phys(*dst);
                    emit_mem_op(bytes, true, &[0x8D], d as u8, *mem);
                }
                MInst::LeaTable { dst, align, data } => {
                    let reg = phys(*dst) as u8;
                    emit_rex(bytes,true,reg,0,0);
                    bytes.extend_from_slice(&[0x8d,modrm(0,reg,5)]);
                    ctx.value_tables.push((bytes.len(),*align,data.clone()));
                    bytes.extend_from_slice(&[0;4]);
                }
                MInst::LeaSymbol {
                    dst,
                    symbol,
                    addend,
                    is_tls,
                } => {
                    let d = phys(*dst);
                    if *is_tls {
                        // `mov dst, fs:[0]; lea dst, [dst + TPOFF32]`
                        bytes.push(0x64);
                        emit_rex(bytes, true, d as u8, 0, 0);
                        bytes.extend_from_slice(&[0x8B, modrm(0, d as u8, 4), 0x25, 0, 0, 0, 0]);
                        emit_rex(bytes, true, d as u8, 0, d as u8);
                        bytes.push(0x8D);
                        bytes.push(modrm(2, d as u8, d as u8));
                        // L31: When `d` is `r12` or `rsp` (`(d & 7) == 4`), ModRM rm=4 requires SIB `0x24`!
                        if ((d as u8) & 7) == 4 {
                            bytes.push(0x24);
                        }
                        let patch = bytes.len() as u64;
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                        relocations.push(CodeRelocation {
                            offset: patch,
                            target: symbol.clone(),
                            addend: *addend,
                            kind: CodeRelocationKind::TlsLocalExec,
                        });
                    } else {
                        // `lea dst, [rip + disp32]`
                        emit_rex(bytes, true, d as u8, 0, 0);
                        bytes.push(0x8D);
                        bytes.push(modrm(0, d as u8, 5));
                        let patch = bytes.len() as u64;
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                        relocations.push(CodeRelocation {
                            offset: patch,
                            target: symbol.clone(),
                            addend: *addend - 4,
                            kind: CodeRelocationKind::PcRelative,
                        });
                    }
                }
                MInst::CallDirect {
                    symbol,
                    has_wide_vec_arg,
                    ..
                } => {
                    if emit_vzeroupper && !*has_wide_vec_arg {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    bytes.push(0xE8);
                    let patch = bytes.len() as u64;
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    relocations.push(CodeRelocation {
                        offset: patch,
                        target: symbol.clone(),
                        addend: -4,
                        kind: CodeRelocationKind::Call,
                    });
                }
                MInst::TailCallDirect {
                    symbol,
                    has_wide_vec_arg,
                    ..
                } => {
                    if emit_vzeroupper && !*has_wide_vec_arg {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    if Some(bi) != fast_no_epilogue_bi {
                        frame.emit_epilogue_body(mfunc, bytes, true);
                    }
                    bytes.push(0xE9);
                    let patch = bytes.len() as u64;
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    relocations.push(CodeRelocation {
                        offset: patch,
                        target: symbol.clone(),
                        addend: -4,
                        kind: CodeRelocationKind::Call,
                    });
                }
                MInst::CallIndirect {
                    target,
                    has_wide_vec_arg,
                    ..
                } => {
                    if emit_vzeroupper && !*has_wide_vec_arg {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    let t = phys(*target);
                    if (t as u8) >= 8 {
                        bytes.push(0x41);
                    }
                    bytes.push(0xFF);
                    bytes.push(modrm(3, 2, t as u8));
                }
                MInst::Jmp { target } => {
                    let is_long = use_long_branch[ctx.branch_idx];
                    if is_long {
                        bytes.push(0xE9);
                        fixups.push((bytes.len(), *target, ctx.branch_idx, true));
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                    } else {
                        bytes.push(0xEB);
                        fixups.push((bytes.len(), *target, ctx.branch_idx, false));
                        bytes.push(0);
                    }
                    ctx.branch_idx += 1;
                }
                MInst::Jcc { cc, target } => {
                    let is_long = use_long_branch[ctx.branch_idx];
                    if is_long {
                        bytes.push(0x0F);
                        bytes.push(0x80 + cc_code(*cc));
                        fixups.push((bytes.len(), *target, ctx.branch_idx, true));
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                    } else {
                        bytes.push(0x70 + cc_code(*cc));
                        fixups.push((bytes.len(), *target, ctx.branch_idx, false));
                        bytes.push(0);
                    }
                    ctx.branch_idx += 1;
                }
                MInst::JumpTable { idx, tmp, targets } => {
                    // `leaq .Ljt(%rip), %r11` (7B: 4C 8D 1D rel32)
                    bytes.extend_from_slice(&[0x4C, 0x8D, 0x1D]);
                    let lea_patch = bytes.len();
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    jump_tables.push((lea_patch, targets.clone()));
                    // `movslq (%r11, %idx, 4), %tmp`
                    let t = phys(*tmp);
                    emit_mem_op(
                        bytes,
                        true,
                        &[0x63],
                        t as u8,
                        MemOp {
                            base: Reg::Phys(PReg::R11),
                            index: Some((*idx, 4)),
                            disp: 0,
                        },
                    );
                    // `addq %r11, %tmp`
                    emit_alu_rr_w(bytes, true, 0x01, t, PReg::R11);
                    // `jmpq *%tmp`
                    if (t as u8) >= 8 {
                        bytes.push(0x41);
                    }
                    bytes.push(0xFF);
                    bytes.push(modrm(3, 4, t as u8));
                }
                MInst::Ret { .. } => {
                    if frame.exit_frames.is_some() || Some(bi) == fast_no_epilogue_bi {
                        bytes.push(0xC3); // bare shrink-wrapped fast-path `ret`!
                        return None;
                    }
                    let participates = match epilogue_share {
                        EpilogueShareMode::None => false,
                        EpilogueShareMode::ColdOnly => is_cold_block,
                        EpilogueShareMode::All => true,
                    };
                    if participates {
                        ctx.rets_seen += 1;
                        if ctx.rets_seen < shared_ret_total {
                            let is_long = use_long_branch[ctx.branch_idx];
                            if is_long {
                                bytes.push(0xE9);
                                fixups.push((
                                    bytes.len(),
                                    SHARED_EPILOGUE_LABEL,
                                    ctx.branch_idx,
                                    true,
                                ));
                                bytes.extend_from_slice(&0i32.to_le_bytes());
                            } else {
                                bytes.push(0xEB);
                                fixups.push((
                                    bytes.len(),
                                    SHARED_EPILOGUE_LABEL,
                                    ctx.branch_idx,
                                    false,
                                ));
                                bytes.push(0);
                            }
                            ctx.branch_idx += 1;
                            return None;
                        }
                        label_offsets.insert(SHARED_EPILOGUE_LABEL, bytes.len());
                    }
                    if emit_vzeroupper && !mfunc.ret_is_wide_vec {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    frame.emit_epilogue_body(mfunc, bytes, false);
                    bytes.push(0xC3); // ret
                }
                MInst::MulHi {
                    dst,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    emit_wide_mul(bytes, l, r, *signed);
                    if d != PReg::Rdx {
                        emit_mov_rr(bytes, d, PReg::Rdx);
                    }
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let dlo = phys(*dst_lo);
                    let dhi = phys(*dst_hi);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    emit_wide_mul(bytes, l, r, *signed);
                    if dlo == PReg::Rdx && dhi == PReg::Rax {
                        // `xchg rax, rdx` (`48 92`)
                        bytes.extend_from_slice(&[0x48, 0x92]);
                    } else if dlo == PReg::Rdx {
                        if dhi != PReg::Rdx {
                            emit_mov_rr(bytes, dhi, PReg::Rdx);
                        }
                        emit_mov_rr(bytes, PReg::Rdx, PReg::Rax);
                    } else if dhi == PReg::Rax {
                        if dlo != PReg::Rax {
                            emit_mov_rr(bytes, dlo, PReg::Rax);
                        }
                        emit_mov_rr(bytes, PReg::Rax, PReg::Rdx);
                    } else {
                        if dlo != PReg::Rax {
                            emit_mov_rr(bytes, dlo, PReg::Rax);
                        }
                        if dhi != PReg::Rdx {
                            emit_mov_rr(bytes, dhi, PReg::Rdx);
                        }
                    }
                }
                MInst::BitOp {
                    kind,
                    bits,
                    dst,
                    src,
                    nonzero,
                } => {
                    let has_bmi1 = mfunc
                        .target_features
                        .has(kfrc_cfg_ir::TargetFeatureSet::BMI1);
                    let has_lzcnt = mfunc
                        .target_features
                        .has(kfrc_cfg_ir::TargetFeatureSet::LZCNT);
                    emit_bit_op(
                        bytes,
                        *kind,
                        *bits,
                        phys(*dst),
                        phys(*src),
                        *nonzero,
                        is_cold_block,
                        has_bmi1,
                        has_lzcnt,
                    );
                }
                MInst::RotateImm {
                    dst,
                    src,
                    imm,
                    left,
                    bits,
                } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let sub = if *left { 0u8 } else { 1u8 };
                    if d != s {
                        emit_mov_rr_w(bytes, *bits == 64, d, s);
                    }
                    match *bits {
                        64 => {
                            emit_rex(bytes, true, 0, 0, d as u8);
                            bytes.extend_from_slice(&[0xC1, modrm(3, sub, d as u8), *imm]);
                        }
                        32 => {
                            emit_rex(bytes, false, 0, 0, d as u8);
                            bytes.extend_from_slice(&[0xC1, modrm(3, sub, d as u8), *imm]);
                        }
                        16 => {
                            bytes.push(0x66);
                            emit_rex(bytes, false, 0, 0, d as u8);
                            bytes.extend_from_slice(&[0xC1, modrm(3, sub, d as u8), *imm]);
                            emit_rex(bytes, false, d as u8, 0, d as u8);
                            bytes.extend_from_slice(&[0x0F, 0xB7, modrm(3, d as u8, d as u8)]);
                        }
                        _ => {
                            if (d as u8) >= 4 {
                                bytes.push(0x40 | (((d as u8) >> 3) & 1));
                            }
                            bytes.extend_from_slice(&[0xC0, modrm(3, sub, d as u8), *imm]);
                            if (d as u8) >= 4 {
                                let rex = 0x40
                                    | (if (d as u8) >= 8 { 4 } else { 0 })
                                    | (if (d as u8) >= 8 { 1 } else { 0 });
                                bytes.push(rex);
                            }
                            bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, d as u8, d as u8)]);
                        }
                    }
                }
                MInst::RotateCl {
                    dst,
                    src,
                    cnt,
                    left,
                    bits,
                } => {
                    let d = phys(*dst);
                    let l = phys(*src);
                    let r = phys(*cnt);
                    let rex_w = *bits == 64;
                    let sub = if *left { 0u8 } else { 1u8 };
                    let shift_dst = if l == PReg::Rcx {
                        if r == PReg::R11 {
                            bytes.extend_from_slice(&[0x49, 0x87, 0xCB]); // xchg rcx, r11
                            PReg::R11
                        } else if d != PReg::Rcx && d != r {
                            emit_mov_rr_w(bytes, rex_w, d, PReg::Rcx);
                            if r != PReg::Rcx {
                                emit_mov_rr_w(bytes, false, PReg::Rcx, r);
                            }
                            d
                        } else {
                            emit_mov_rr_w(bytes, rex_w, PReg::R11, PReg::Rcx);
                            if r != PReg::Rcx {
                                emit_mov_rr_w(bytes, false, PReg::Rcx, r);
                            }
                            PReg::R11
                        }
                    } else {
                        if r != PReg::Rcx {
                            emit_mov_rr_w(bytes, false, PReg::Rcx, r);
                        }
                        let sd = if d == PReg::Rcx { PReg::R11 } else { d };
                        if sd != l {
                            emit_mov_rr_w(bytes, rex_w, sd, l);
                        }
                        sd
                    };
                    match *bits {
                        64 => {
                            emit_rex(bytes, true, 0, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[0xD3, modrm(3, sub, shift_dst as u8)]);
                        }
                        32 => {
                            emit_rex(bytes, false, 0, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[0xD3, modrm(3, sub, shift_dst as u8)]);
                        }
                        16 => {
                            bytes.push(0x66);
                            emit_rex(bytes, false, 0, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[0xD3, modrm(3, sub, shift_dst as u8)]);
                            emit_rex(bytes, false, shift_dst as u8, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xB7,
                                modrm(3, shift_dst as u8, shift_dst as u8),
                            ]);
                        }
                        _ => {
                            if (shift_dst as u8) >= 4 {
                                bytes.push(0x40 | (((shift_dst as u8) >> 3) & 1));
                            }
                            bytes.extend_from_slice(&[0xD2, modrm(3, sub, shift_dst as u8)]);
                            if (shift_dst as u8) >= 4 {
                                let rex = 0x40
                                    | (if (shift_dst as u8) >= 8 { 4 } else { 0 })
                                    | (if (shift_dst as u8) >= 8 { 1 } else { 0 });
                                bytes.push(rex);
                            }
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xB6,
                                modrm(3, shift_dst as u8, shift_dst as u8),
                            ]);
                        }
                    }
                    if shift_dst != d {
                        emit_mov_rr_w(bytes, rex_w, d, shift_dst);
                    }
                }
                MInst::AluOverflow {
                    is_sub,
                    signed,
                    is_32,
                    dst,
                    ovf,
                    lhs,
                    rhs,
                } => {
                    let d = phys(*dst);
                    let o = phys(*ovf);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    let rex_w = !*is_32;
                    let op_byte = if *is_sub { 0x29u8 } else { 0x01u8 };
                    if !*is_sub {
                        if d == l {
                            emit_alu_rr_w(bytes, rex_w, op_byte, d, r);
                        } else if d == r {
                            emit_alu_rr_w(bytes, rex_w, op_byte, d, l);
                        } else {
                            emit_mov_rr_w(bytes, rex_w, d, l);
                            emit_alu_rr_w(bytes, rex_w, op_byte, d, r);
                        }
                    } else if d == l {
                        emit_alu_rr_w(bytes, rex_w, op_byte, d, r);
                    } else if d == r {
                        if l == PReg::R11 {
                            // `sub r11, d; mov d, r11` preserves exact `sub` flags without clobbering `R11`.
                            emit_alu_rr_w(bytes, rex_w, op_byte, PReg::R11, d);
                            emit_mov_rr_w(bytes, rex_w, d, PReg::R11);
                        } else if d == PReg::R11 {
                            // Both `d` and `r` are `R11`: preserve `l` across `sub l, r11` (push/pop/mov
                            // do not modify EFLAGS, so `setcc` still sees exact `sub` OF/CF!).
                            emit_push(bytes, l);
                            emit_alu_rr_w(bytes, rex_w, op_byte, l, PReg::R11);
                            emit_mov_rr_w(bytes, rex_w, PReg::R11, l);
                            emit_pop(bytes, l);
                        } else {
                            emit_mov_rr_w(bytes, rex_w, PReg::R11, r);
                            emit_mov_rr_w(bytes, rex_w, d, l);
                            emit_alu_rr_w(bytes, rex_w, op_byte, d, PReg::R11);
                        }
                    } else {
                        emit_mov_rr_w(bytes, rex_w, d, l);
                        emit_alu_rr_w(bytes, rex_w, op_byte, d, r);
                    }
                    let set_op = if *signed { 0x90u8 } else { 0x92u8 };
                    if (o as u8) >= 4 {
                        bytes.push(0x40 | (((o as u8) >> 3) & 1));
                    }
                    bytes.extend_from_slice(&[0x0F, set_op, modrm(3, 0, o as u8)]);
                    if (o as u8) >= 4 {
                        let rex = 0x40
                            | (if (o as u8) >= 8 { 4 } else { 0 })
                            | (if (o as u8) >= 8 { 1 } else { 0 });
                        bytes.push(rex);
                    }
                    bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, o as u8, o as u8)]);
                }
                MInst::ShrdImm { dst, lo, hi, imm } => {
                    let d = phys(*dst);
                    let l = phys(*lo);
                    let h = phys(*hi);
                    if d == h && d != l && l == PReg::R11 {
                        // `shrd r11, h, imm; mov d, r11` without clobbering `R11`.
                        emit_rex(bytes, true, h as u8, 0, PReg::R11 as u8);
                        bytes.extend_from_slice(&[
                            0x0F,
                            0xAC,
                            modrm(3, h as u8, PReg::R11 as u8),
                            *imm,
                        ]);
                        emit_mov_rr(bytes, d, PReg::R11);
                    } else if d == h && d != l && d == PReg::R11 {
                        // `d == h == R11`, `l != R11`: preserve `l` across `shrd l, r11, imm`.
                        emit_push(bytes, l);
                        emit_rex(bytes, true, PReg::R11 as u8, 0, l as u8);
                        bytes.extend_from_slice(&[
                            0x0F,
                            0xAC,
                            modrm(3, PReg::R11 as u8, l as u8),
                            *imm,
                        ]);
                        emit_mov_rr(bytes, PReg::R11, l);
                        emit_pop(bytes, l);
                    } else {
                        let h_reg = if d == h && d != l {
                            emit_mov_rr(bytes, PReg::R11, h);
                            emit_mov_rr(bytes, d, l);
                            PReg::R11
                        } else {
                            if d != l {
                                emit_mov_rr(bytes, d, l);
                            }
                            h
                        };
                        // `shrdq $imm, h_reg, d` (`REX.W 0F AC /r imm8`)
                        emit_rex(bytes, true, h_reg as u8, 0, d as u8);
                        bytes.extend_from_slice(&[0x0F, 0xAC, modrm(3, h_reg as u8, d as u8), *imm]);
                    }
                }
                MInst::ShrdCl { dst, lo, hi, cnt } => {
                    let d = phys(*dst);
                    let l = phys(*lo);
                    let h = phys(*hi);
                    let c = phys(*cnt);
                    debug_assert_eq!(c, PReg::Rcx, "ShrdCl count must be in Rcx");
                    if d == l {
                        // `shrdq %cl, h, d` (`REX.W 0F AD /r`) — safe even when `d == Rcx` or `d == h`.
                        emit_rex(bytes, true, h as u8, 0, d as u8);
                        bytes.extend_from_slice(&[0x0F, 0xAD, modrm(3, h as u8, d as u8)]);
                    } else if d == PReg::Rcx {
                        // `d == Rcx && l != Rcx`: must not clobber `%cl` before `shrdq`.
                        if l == PReg::R11 {
                            emit_rex(bytes, true, h as u8, 0, PReg::R11 as u8);
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xAD,
                                modrm(3, h as u8, PReg::R11 as u8),
                            ]);
                            emit_mov_rr(bytes, PReg::Rcx, PReg::R11);
                        } else if h == PReg::R11 {
                            emit_push(bytes, l);
                            emit_rex(bytes, true, PReg::R11 as u8, 0, l as u8);
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xAD,
                                modrm(3, PReg::R11 as u8, l as u8),
                            ]);
                            emit_mov_rr(bytes, PReg::Rcx, l);
                            emit_pop(bytes, l);
                        } else {
                            emit_mov_rr(bytes, PReg::R11, l);
                            emit_rex(bytes, true, h as u8, 0, PReg::R11 as u8);
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xAD,
                                modrm(3, h as u8, PReg::R11 as u8),
                            ]);
                            emit_mov_rr(bytes, PReg::Rcx, PReg::R11);
                        }
                    } else if d == h && l == PReg::R11 {
                        emit_rex(bytes, true, h as u8, 0, PReg::R11 as u8);
                        bytes.extend_from_slice(&[0x0F, 0xAD, modrm(3, h as u8, PReg::R11 as u8)]);
                        emit_mov_rr(bytes, d, PReg::R11);
                    } else if d == h && d == PReg::R11 {
                        emit_push(bytes, l);
                        emit_rex(bytes, true, PReg::R11 as u8, 0, l as u8);
                        bytes.extend_from_slice(&[0x0F, 0xAD, modrm(3, PReg::R11 as u8, l as u8)]);
                        emit_mov_rr(bytes, PReg::R11, l);
                        emit_pop(bytes, l);
                    } else {
                        let h_reg = if d == h {
                            emit_mov_rr(bytes, PReg::R11, h);
                            emit_mov_rr(bytes, d, l);
                            PReg::R11
                        } else {
                            emit_mov_rr(bytes, d, l);
                            h
                        };
                        // `shrdq %cl, h_reg, d` (`REX.W 0F AD /r`)
                        emit_rex(bytes, true, h_reg as u8, 0, d as u8);
                        bytes.extend_from_slice(&[0x0F, 0xAD, modrm(3, h_reg as u8, d as u8)]);
                    }
                }
                MInst::AddCarry {
                    dst_lo,
                    carry,
                    lhs,
                    rhs,
                } => {
                    let d = phys(*dst_lo);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if d == l {
                        emit_alu_rr_w(bytes, true, 0x01, d, r);
                    } else if d == r {
                        emit_alu_rr_w(bytes, true, 0x01, d, l);
                    } else {
                        emit_mov_rr(bytes, d, l);
                        emit_alu_rr_w(bytes, true, 0x01, d, r);
                    }
                    if let Some(c_reg) = carry {
                        let c = phys(*c_reg);
                        if (c as u8) >= 4 {
                            bytes.push(0x40 | (((c as u8) >> 3) & 1));
                        }
                        bytes.extend_from_slice(&[0x0F, 0x90 + cc_code(CondCode::B), modrm(3, 0, c as u8)]);
                        if (c as u8) >= 4 {
                            let rex = 0x40
                                | (if (c as u8) >= 8 { 4 } else { 0 })
                                | (if (c as u8) >= 8 { 1 } else { 0 });
                            bytes.push(rex);
                        }
                        bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, c as u8, c as u8)]);
                    }
                }
                MInst::AddCarryImm { dst, lhs, imm } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    if d != l {
                        emit_mov_rr(bytes, d, l);
                    }
                    // INC/DEC preserve CF; LEA preserves all flags.
                    fusion = Some(bytes.len());
                    emit_alu_ri_w(bytes, true, 0, d, *imm);
                }
                MInst::AdcRR { dst, lhs, rhs } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if d == l {
                        emit_alu_rr_w(bytes, true, 0x11, d, r);
                    } else if d == r {
                        emit_alu_rr_w(bytes, true, 0x11, d, l);
                    } else {
                        emit_mov_rr(bytes, d, l);
                        emit_alu_rr_w(bytes, true, 0x11, d, r);
                    }
                }
                MInst::AdcRI { dst, lhs, imm } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    if d != l {
                        emit_mov_rr(bytes, d, l);
                    }
                    emit_alu_ri_w(bytes, true, 2, d, *imm);
                }
                MInst::Bswap { bits, dst, src } => {
                    emit_bswap(bytes, *bits, phys(*dst), phys(*src));
                }
                MInst::MFence => {
                    bytes.extend_from_slice(&[0x0F, 0xAE, 0xF0]); // mfence
                }
                MInst::VZeroUpper => {
                    bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                }
                MInst::ZeroXmm { dst } => {
                    emit_zero_xmm(bytes, use_vex_128, dst.to_phys().0);
                }
                MInst::MovToXmm { xmm, src, is_f32 } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        emit_vex_rr(bytes, 1, 1, u8::from(!*is_f32), 0, 0x6E, x, 0, phys(*src) as u8);
                    } else {
                        emit_mov_xmm_from_gpr(bytes, x, phys(*src), *is_f32);
                    }
                }
                MInst::MovHiToXmm { dst, lo, src, tmp } => {
                    let d = dst.to_phys().0;
                    let l = lo.to_phys().0;
                    let t = tmp.to_phys().0;
                    debug_assert!(t != l && t != d, "MovHiToXmm tmp must be EarlyDef distinct from lo/dst");
                    if use_vex_128 {
                        emit_vex_rr(bytes, 1, 1, 1, 0, 0x6E, t, 0, phys(*src) as u8);
                        emit_vex_rr(bytes, 1, 1, 0, 0, 0x6C, d, l, t);
                    } else {
                        emit_movdqa_rr(bytes, false, d, l);
                        emit_mov_xmm_from_gpr(bytes, t, phys(*src), false);
                        emit_punpcklqdq(bytes, d, t);
                    }
                }
                MInst::MovFromXmm { dst, xmm, is_f32 } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        emit_vex_rr(bytes, 1, 1, u8::from(!*is_f32), 0, 0x7E, x, 0, phys(*dst) as u8);
                    } else {
                        emit_mov_gpr_from_xmm(bytes, phys(*dst), x, *is_f32);
                    }
                }
                MInst::MovHiFromXmm { dst, xmm, tmp } => {
                    let x = xmm.to_phys().0;
                    let t = tmp.to_phys().0;
                    if use_vex_128 {
                        // VEX.128.66.0F.WIG 70 /r ib: vpshufd t, x, 0xEE; vmovq dst, t
                        emit_vex_rr(bytes, 1, 1, 0, 0, 0x70, t, 0, x);
                        bytes.push(0xEE);
                        emit_vex_rr(bytes, 1, 1, 1, 0, 0x7E, t, 0, phys(*dst) as u8);
                    } else {
                        emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], t, x);
                        bytes.push(0xEE);
                        emit_mov_gpr_from_xmm(bytes, phys(*dst), t, false);
                    }
                }
                MInst::MovXmm { dst, src } => {
                    emit_movdqa_rr(bytes, use_vex_128, dst.to_phys().0, src.to_phys().0);
                }
                MInst::LoadFloat { dst, mem, is_f32 } => {
                    let x = match *dst {
                        XmmOperand::Phys(r) => r.0,
                        XmmOperand::Virt(v) => {
                            panic!("unallocated virtual XMM register {v:?} reached x86-64 encoder")
                        }
                    };
                    if use_vex_128 {
                        emit_vex_mem(
                            bytes,
                            1,
                            if *is_f32 { 2 } else { 3 },
                            0,
                            0,
                            0x10,
                            x,
                            0,
                            *mem,
                        );
                    } else {
                        bytes.push(if *is_f32 { 0xF3 } else { 0xF2 });
                        emit_mem_op(bytes, false, &[0x0F, 0x10], x, *mem);
                    }
                }
                MInst::StoreFloat { src, mem, is_f32 } => {
                    let x = match *src {
                        XmmOperand::Phys(r) => r.0,
                        XmmOperand::Virt(v) => {
                            panic!("unallocated virtual XMM register {v:?} reached x86-64 encoder")
                        }
                    };
                    if use_vex_128 {
                        emit_vex_mem(
                            bytes,
                            1,
                            if *is_f32 { 2 } else { 3 },
                            0,
                            0,
                            0x11,
                            x,
                            0,
                            *mem,
                        );
                    } else {
                        bytes.push(if *is_f32 { 0xF3 } else { 0xF2 });
                        emit_mem_op(bytes, false, &[0x0F, 0x11], x, *mem);
                    }
                }
                MInst::LoadXmmInt { xmm, mem, kind } => {
                    use crate::mir::XmmIntLoad::*;
                    let x = xmm.to_phys().0;
                    let (prefix, pp, map, opcode) = match kind {
                        Dword => (0x66, 1, 1, 0x6e),
                        Qword => (0xf3, 2, 1, 0x7e),
                        BytesToDwords => (0x66, 1, 2, 0x31),
                    };
                    if use_vex_128 {
                        emit_vex_mem(bytes, map, pp, 0, 0, opcode, x, 0, *mem);
                    } else {
                        bytes.push(prefix);
                        if map == 2 {
                            emit_mem_op(bytes, false, &[0x0f, 0x38, opcode], x, *mem);
                        } else {
                            emit_mem_op(bytes, false, &[0x0f, opcode], x, *mem);
                        }
                    }
                }
                MInst::LoadXmm128 { xmm, mem } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        // VEX.128.F3.0F.WIG 6F /r: vmovdqu xmm, [mem] (avoids 70-cycle AVX-SSE stall!)
                        emit_vex_mem(bytes, 1, 2, 0, 0, 0x6F, x, 0, *mem);
                    } else {
                        bytes.push(0xF3);
                        emit_mem_op(bytes, false, &[0x0F, 0x6F], x, *mem);
                    }
                }
                MInst::StoreXmm128 { mem, xmm } => {
                    let x = xmm.to_phys().0;
                    if use_vex_128 {
                        // VEX.128.F3.0F.WIG 7F /r: vmovdqu [mem], xmm (avoids 70-cycle AVX-SSE stall!)
                        emit_vex_mem(bytes, 1, 2, 0, 0, 0x7F, x, 0, *mem);
                    } else {
                        bytes.push(0xF3);
                        emit_mem_op(bytes, false, &[0x0F, 0x7F], x, *mem);
                    }
                }
                MInst::ZeroVecWide { dst, is_512: _ } => {
                    // VEX.128.66.0F.WIG EF /r: `vpxor xmm_d, xmm_d, xmm_d` architecturally zeroes
                    // all 256/512 bits of `ymm_d`/`zmm_d` (`d < 16`) with 0-latency rename!
                    let d = dst.to_phys().0;
                    emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, d, d, d);
                }
                MInst::BroadcastVecWide {
                    dst,
                    src,
                    elem_bytes,
                    is_512,
                } => {
                    let d = dst.to_phys().0;
                    // VEX.128.66.0F.W0/W1 6E /r: `vmovd`/`vmovq xmm_d, src`
                    let w = u8::from(*elem_bytes == 8);
                    emit_vex_rr(bytes, 1, 1, w, 0, 0x6E, d, 0, phys(*src) as u8);
                    let opcode = match *elem_bytes {
                        1 => 0x78u8, // vpbroadcastb
                        2 => 0x79u8, // vpbroadcastw
                        4 => 0x58u8, // vpbroadcastd
                        8 => 0x59u8, // vpbroadcastq
                        other => panic!("unsupported BroadcastVecWide elem_bytes {other}"),
                    };
                    if *is_512 {
                        emit_evex512_rr(bytes, 2, 1, 0, opcode, d, 0, d);
                    } else {
                        emit_vex_rr(bytes, 2, 1, 0, 1, opcode, d, 0, d);
                    }
                }
                MInst::LoadVecWide { reg, mem, is_512 } => {
                    let r = reg.to_phys().0;
                    if *is_512 {
                        // EVEX.512.F3.0F.W1 6F /r: vmovdqu64 zmm, [mem]
                        emit_evex512_mem(bytes, 1, 2, 1, 0x6F, r, 0, *mem);
                    } else {
                        // VEX.256.F3.0F.WIG 6F /r: vmovdqu ymm, [mem]
                        emit_vex_mem(bytes, 1, 2, 0, 1, 0x6F, r, 0, *mem);
                    }
                }
                MInst::StoreVecWide { mem, reg, is_512 } => {
                    let r = reg.to_phys().0;
                    if *is_512 {
                        // EVEX.512.F3.0F.W1 7F /r: vmovdqu64 [mem], zmm
                        emit_evex512_mem(bytes, 1, 2, 1, 0x7F, r, 0, *mem);
                    } else {
                        // VEX.256.F3.0F.WIG 7F /r: vmovdqu [mem], ymm
                        emit_vex_mem(bytes, 1, 2, 0, 1, 0x7F, r, 0, *mem);
                    }
                }
                MInst::MovVecWide { dst, src, is_512 } => {
                    let d = dst.to_phys().0;
                    let s = src.to_phys().0;
                    if d != s {
                        if *is_512 {
                            // EVEX.512.66.0F.W1 6F /r: vmovdqa64 zmm, zmm
                            emit_evex512_rr(bytes, 1, 1, 1, 0x6F, d, 0, s);
                        } else {
                            // VEX.256.66.0F.WIG 6F /r: vmovdqa ymm, ymm
                            emit_vex_rr(bytes, 1, 1, 0, 1, 0x6F, d, 0, s);
                        }
                    }
                }
                MInst::SimdWideXmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    rhs_mem,
                    is_512,
                    bitmask_dst,
                    tmp,
                } => {
                    emit_simd_wide_xmm(
                        bytes,
                        *op,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                        *rhs_mem,
                        *is_512,
                        bitmask_dst.map(phys),
                        tmp.map(|t| t.to_phys().0),
                    );
                }
                MInst::Vpternlogq512 {
                    dst,
                    src1,
                    src2,
                    src3,
                    src3_mem,
                    imm8,
                } => {
                    let d = dst.to_phys().0;
                    let s1 = src1.to_phys().0;
                    let s2 = src2.to_phys().0;
                    if d != s1 {
                        // `vmovdqa64 zmm_d, zmm_s1`
                        emit_evex512_rr(bytes, 1, 1, 1, 0x6F, d, 0, s1);
                    }
                    if let Some(mem) = *src3_mem {
                        // EVEX.512.66.0F3A.W1 25 /r ib: `vpternlogq $imm8, [mem], zmm_s2, zmm_d`
                        emit_evex512_mem(bytes, 3, 1, 1, 0x25, d, s2, mem);
                    } else {
                        let s3 = src3.to_phys().0;
                        emit_evex512_rr(bytes, 3, 1, 1, 0x25, d, s2, s3);
                    }
                    bytes.push(*imm8);
                }
                MInst::FloatBinOpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_binop_xmm(
                        bytes,
                        use_vex_128,
                        *op,
                        *is_f32,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                    );
                }
                MInst::FloatCmpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_cmp_xmm(
                        bytes,
                        use_vex_128,
                        *op,
                        *is_f32,
                        phys(*dst),
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                    );
                }
                MInst::FloatToFloatXmm {
                    src_is_f32,
                    dst_is_f32,
                    dst,
                    src,
                } => {
                    emit_float_to_float_xmm(
                        bytes,
                        use_vex_128,
                        *src_is_f32,
                        *dst_is_f32,
                        dst.to_phys().0,
                        src.to_phys().0,
                    );
                }
                MInst::IntToFloatXmm {
                    src_bits,
                    src_signed,
                    dst_is_f32,
                    dst,
                    src,
                    tmp_gpr,
                } => {
                    emit_int_to_float_xmm(
                        bytes,
                        use_vex_128,
                        *src_bits,
                        *src_signed,
                        *dst_is_f32,
                        dst.to_phys().0,
                        phys(*src),
                        tmp_gpr.map(phys),
                    );
                }
                MInst::FloatToIntXmm {
                    src_is_f32,
                    dst_bits,
                    dst_signed,
                    dst,
                    src,
                    tmp_xmm1,
                    tmp_xmm2,
                } => {
                    emit_float_to_int_xmm(
                        bytes,
                        use_vex_128,
                        *src_is_f32,
                        *dst_bits,
                        *dst_signed,
                        phys(*dst),
                        src.to_phys().0,
                        tmp_xmm1.map(|x| x.to_phys().0),
                        tmp_xmm2.map(|x| x.to_phys().0),
                    );
                }
                MInst::FloatUnaryXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_unary_xmm(
                        bytes,
                        use_vex_128,
                        *op,
                        *is_f32,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.map(|x| x.to_phys().0),
                    );
                }
                MInst::Simd128Xmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    bitmask_dst,
                    tmp1,
                    tmp2,
                    ..
                } => {
                    emit_simd128_xmm(
                        bytes,
                        use_vex_128,
                        *op,
                        dst.to_phys().0,
                        lhs.to_phys().0,
                        rhs.to_phys().0,
                        bitmask_dst.map(phys),
                        tmp1.map(|x| x.to_phys().0),
                        tmp2.map(|x| x.to_phys().0),
                    );
                }
                MInst::ParallelCopyXmm(_) => {
                    unreachable!("ParallelCopyXmm must be eliminated during SSA construction")
                }
                MInst::InlineAsm {
                    code,
                    relocs,
                    align,
                    ..
                } => {
                    if *align >= 2 {
                        let a = *align as usize;
                        let rem = bytes.len() % a;
                        if rem != 0 {
                            emit_nop_padding(bytes, a - rem);
                        }
                    }
                    let base_off = bytes.len();
                    bytes.extend_from_slice(code);
                    for (ro, rk, sym, addend) in relocs {
                        relocations.push(CodeRelocation {
                            offset: (base_off + *ro as usize) as u64,
                            target: sym.clone(),
                            kind: *rk,
                            addend: *addend,
                        });
                    }
                }
                MInst::InlineAsmRendered(asm) => {
                    let base_off = bytes.len() as u64;
                    let (asm_bytes, asm_relocs) =
                        crate::inline_asm_encode::encode_inline_asm(&asm.rendered, asm.att_syntax);
                    bytes.extend_from_slice(&asm_bytes);
                    for mut r in asm_relocs {
                        r.offset += base_off;
                        relocations.push(r);
                    }
                }
                MInst::Trap => {
                    bytes.extend_from_slice(&[0x0F, 0x0B]); // ud2
                }
                MInst::ParallelCopy(_) | MInst::SlotAddr { .. } => {}
            }
    fusion
}
