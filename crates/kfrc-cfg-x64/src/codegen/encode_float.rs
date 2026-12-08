use kfrc_body::{BinaryOp, CastKind, FloatIntrinsic};

use crate::mir::{CondCode, PReg};
use super::encode_gpr::*;

pub(super) fn emit_mov_xmm_from_gpr(bytes: &mut Vec<u8>, xmm: u8, gpr: PReg, is_f32: bool) {
    bytes.push(0x66);
    emit_rex(bytes, !is_f32, xmm, 0, gpr as u8);
    bytes.extend_from_slice(&[0x0F, 0x6E, modrm(3, xmm, gpr as u8)]);
}

pub(super) fn emit_mov_gpr_from_xmm(bytes: &mut Vec<u8>, gpr: PReg, xmm: u8, is_f32: bool) {
    bytes.push(0x66);
    emit_rex(bytes, !is_f32, xmm, 0, gpr as u8);
    bytes.extend_from_slice(&[0x0F, 0x7E, modrm(3, xmm, gpr as u8)]);
}

pub(super) fn emit_punpcklqdq(bytes: &mut Vec<u8>, dst_xmm: u8, src_xmm: u8) {
    bytes.push(0x66);
    emit_rex(bytes, false, dst_xmm, 0, src_xmm);
    bytes.extend_from_slice(&[0x0F, 0x6C, modrm(3, dst_xmm, src_xmm)]);
}

pub(super) fn emit_movhlps(bytes: &mut Vec<u8>, dst_xmm: u8, src_xmm: u8) {
    emit_rex(bytes, false, dst_xmm, 0, src_xmm);
    bytes.extend_from_slice(&[0x0F, 0x12, modrm(3, dst_xmm, src_xmm)]);
}

pub(super) fn emit_ucomis(bytes: &mut Vec<u8>, is_f32: bool, a_xmm: u8, b_xmm: u8) {
    if !is_f32 {
        bytes.push(0x66);
    }
    emit_rex(bytes, false, a_xmm, 0, b_xmm);
    bytes.extend_from_slice(&[0x0F, 0x2E, modrm(3, a_xmm, b_xmm)]);
}


pub(super) fn emit_float_cmp_xmm(
    bytes: &mut Vec<u8>,
    op: BinaryOp,
    is_f32: bool,
    dst: PReg,
    lhs: u8,
    rhs: u8,
) {
    match op {
        BinaryOp::Gt => {
            emit_ucomis(bytes, is_f32, lhs, rhs);
            emit_setcc_zext(bytes, dst, CondCode::A);
        }
        BinaryOp::Ge => {
            emit_ucomis(bytes, is_f32, lhs, rhs);
            emit_setcc_zext(bytes, dst, CondCode::Ae);
        }
        BinaryOp::Lt => {
            emit_ucomis(bytes, is_f32, rhs, lhs);
            emit_setcc_zext(bytes, dst, CondCode::A);
        }
        BinaryOp::Le => {
            emit_ucomis(bytes, is_f32, rhs, lhs);
            emit_setcc_zext(bytes, dst, CondCode::Ae);
        }
        BinaryOp::Eq => {
            // `mov dst32, 0` (does not clobber flags); `ucomis`; `jp done`; `jne done`; `mov dst32, 1`
            emit_mov_r32_imm32(bytes, dst, 0);
            emit_ucomis(bytes, is_f32, lhs, rhs);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp rel8
            let jp_off = bytes.len() - 1;
            bytes.extend_from_slice(&[0x75, 0x00]); // jne rel8
            let jne_off = bytes.len() - 1;
            emit_mov_r32_imm32(bytes, dst, 1);
            let end = bytes.len();
            bytes[jp_off] = (end - (jp_off + 1)) as u8;
            bytes[jne_off] = (end - (jne_off + 1)) as u8;
        }
        BinaryOp::Ne => {
            // `mov dst32, 1`; `ucomis`; `jp done`; `jne done`; `mov dst32, 0`
            emit_mov_r32_imm32(bytes, dst, 1);
            emit_ucomis(bytes, is_f32, lhs, rhs);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp rel8
            let jp_off = bytes.len() - 1;
            bytes.extend_from_slice(&[0x75, 0x00]); // jne rel8
            let jne_off = bytes.len() - 1;
            emit_mov_r32_imm32(bytes, dst, 0);
            let end = bytes.len();
            bytes[jp_off] = (end - (jp_off + 1)) as u8;
            bytes[jne_off] = (end - (jne_off + 1)) as u8;
        }
        _ => emit_xor_r32_zero(bytes, dst),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_float_cast_xmm(
    bytes: &mut Vec<u8>,
    kind: CastKind,
    src_bits: u8,
    src_signed: bool,
    dst_bits: u8,
    dst_signed: bool,
    dst: PReg,
    src: PReg,
) {
    match kind {
        CastKind::FloatToFloat => {
            if src_bits == dst_bits {
                if dst != src {
                    emit_mov_rr(bytes, dst, src);
                }
            } else if src_bits == 32 && dst_bits == 64 {
                emit_mov_xmm_from_gpr(bytes, 0, src, true);
                bytes.extend_from_slice(&[0xF3, 0x0F, 0x5A, 0xC0]); // cvtss2sd xmm0, xmm0
                emit_mov_gpr_from_xmm(bytes, dst, 0, false);
            } else {
                emit_mov_xmm_from_gpr(bytes, 0, src, false);
                bytes.extend_from_slice(&[0xF2, 0x0F, 0x5A, 0xC0]); // cvtsd2ss xmm0, xmm0
                emit_mov_gpr_from_xmm(bytes, dst, 0, true);
            }
        }
        CastKind::IntToFloat => {
            let dst_is_f32 = dst_bits == 32;
            let pfx = if dst_is_f32 { 0xF3 } else { 0xF2 };
            // Prepare properly sign/zero-extended 64-bit integer in `R11`.
            if src != PReg::R11 {
                emit_mov_rr(bytes, PReg::R11, src);
            }
            if src_bits < 64 {
                if src_signed {
                    let shift = 64 - src_bits;
                    emit_shift_ri64(bytes, 4, PReg::R11, shift); // shl r11, shift
                    emit_shift_ri64(bytes, 7, PReg::R11, shift); // sar r11, shift
                } else if src_bits == 32 {
                    emit_mov_rr_w(bytes, false, PReg::R11, PReg::R11);
                } else {
                    let mask = ((1u64 << src_bits) - 1) as i32;
                    emit_alu_ri_w(bytes, false, 4, PReg::R11, mask); // and r11d, mask
                }
            }
            if src_bits == 64 && !src_signed {
                // Unsigned u64 -> f32/f64: exact IEEE-754 round-to-nearest-even!
                // test r11, r11; js high_bit
                bytes.extend_from_slice(&[0x4D, 0x85, 0xDB]); // test r11, r11
                bytes.extend_from_slice(&[0x78, 0x00]); // js high
                let js_off = bytes.len() - 1;
                bytes.extend_from_slice(&[pfx, 0x49, 0x0F, 0x2A, 0xC3]); // cvtsi2ss/sd xmm0, r11
                bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
                let jmp_off = bytes.len() - 1;
                let high_lbl = bytes.len();
                bytes[js_off] = (high_lbl - (js_off + 1)) as u8;
                // high_bit: xmm1 = r11; r11 = (r11 >> 1) | (r11 & 1) using xmm1/xmm2
                emit_mov_xmm_from_gpr(bytes, 1, PReg::R11, false);
                emit_alu_ri_w(bytes, false, 4, PReg::R11, 1); // and r11d, 1
                emit_mov_xmm_from_gpr(bytes, 2, PReg::R11, false);
                emit_mov_gpr_from_xmm(bytes, PReg::R11, 1, false);
                emit_shift_ri64(bytes, 5, PReg::R11, 1); // shr r11, 1
                emit_mov_xmm_from_gpr(bytes, 1, PReg::R11, false);
                bytes.extend_from_slice(&[0x66, 0x0F, 0xEB, 0xCA]); // por xmm1, xmm2
                emit_mov_gpr_from_xmm(bytes, PReg::R11, 1, false);
                bytes.extend_from_slice(&[pfx, 0x49, 0x0F, 0x2A, 0xC3]); // cvtsi2ss/sd xmm0, r11
                bytes.extend_from_slice(&[pfx, 0x0F, 0x58, 0xC0]); // addss/sd xmm0, xmm0
                let end = bytes.len();
                bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
            } else {
                bytes.extend_from_slice(&[pfx, 0x49, 0x0F, 0x2A, 0xC3]); // cvtsi2ss/sd xmm0, r11
            }
            emit_mov_gpr_from_xmm(bytes, dst, 0, dst_is_f32);
        }
        CastKind::FloatToInt => {
            let src_is_f32 = src_bits == 32;
            let pfx = if src_is_f32 { 0xF3 } else { 0xF2 };
            emit_mov_xmm_from_gpr(bytes, 0, src, src_is_f32);
            if dst_bits == 64 && !dst_signed {
                // f32/f64 -> u64: if val >= 2^63, subtract 2^63, convert, and set bit 63!
                let two_63: u64 = if src_is_f32 {
                    0x5F00_0000
                } else {
                    0x43E0_0000_0000_0000
                };
                emit_mov_r64_imm64(bytes, PReg::R11, two_63);
                emit_mov_xmm_from_gpr(bytes, 1, PReg::R11, src_is_f32);
                emit_ucomis(bytes, src_is_f32, 0, 1);
                bytes.extend_from_slice(&[0x73, 0x00]); // jae large
                let jae_off = bytes.len() - 1;
                // small (< 2^63): cvttss2si/cvttsd2si dst, xmm0
                bytes.push(pfx);
                emit_rex(bytes, true, dst as u8, 0, 0);
                bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst as u8, 0)]);
                bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
                let jmp_off = bytes.len() - 1;
                let large_lbl = bytes.len();
                bytes[jae_off] = (large_lbl - (jae_off + 1)) as u8;
                bytes.extend_from_slice(&[pfx, 0x0F, 0x5C, 0xC1]); // subss/sd xmm0, xmm1
                bytes.push(pfx);
                emit_rex(bytes, true, dst as u8, 0, 0);
                bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst as u8, 0)]);
                // `btsq $63, dst` (`REX.W 0F BA /5 3F`): sets bit 63 without clobbering `R11`
                // even when `dst == R11` (spilled destination)!
                emit_rex(bytes, true, 0, 0, dst as u8);
                bytes.extend_from_slice(&[0x0F, 0xBA, modrm(3, 5, dst as u8), 63]);
                let end = bytes.len();
                bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
            } else {
                // cvttss2si / cvttsd2si dst64, xmm0
                bytes.push(pfx);
                emit_rex(bytes, true, dst as u8, 0, 0);
                bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst as u8, 0)]);
            }
        }
        _ => {
            if dst != src {
                emit_mov_rr(bytes, dst, src);
            }
        }
    }
}

pub(super) fn emit_float_unary_xmm(bytes: &mut Vec<u8>, op: FloatIntrinsic, is_f32: bool) {
    let pfx = if is_f32 { 0xF3 } else { 0xF2 };
    match op {
        FloatIntrinsic::Sqrt => {
            bytes.extend_from_slice(&[pfx, 0x0F, 0x51, 0xC0]); // sqrtss/sd xmm0, xmm0
        }
        FloatIntrinsic::MinNum | FloatIntrinsic::MaxNum => {
            // If xmm1 is NaN, return xmm0; else SSE min/max returns xmm1 if xmm0 is NaN or min/max.
            emit_ucomis(bytes, is_f32, 1, 1);
            bytes.extend_from_slice(&[0x7A, 0x04]); // jp +4 (skip 4-byte min/max)
            let opc = if op == FloatIntrinsic::MinNum {
                0x5D
            } else {
                0x5F
            };
            bytes.extend_from_slice(&[pfx, 0x0F, opc, 0xC1]); // min/maxss/sd xmm0, xmm1
        }
        FloatIntrinsic::Minimum | FloatIntrinsic::Maximum => {
            // NaN-propagating IEEE-754 minimum/maximum:
            // if xmm0 is NaN -> keep xmm0; else if xmm1 is NaN -> mov xmm0, xmm1; else min/max
            emit_ucomis(bytes, is_f32, 0, 0);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp done
            let jp0 = bytes.len() - 1;
            emit_ucomis(bytes, is_f32, 1, 1);
            bytes.extend_from_slice(&[0x7B, 0x00]); // jnp neither_nan
            let jnp1 = bytes.len() - 1;
            bytes.extend_from_slice(&[0x0F, 0x28, 0xC1]); // movaps xmm0, xmm1
            bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
            let jmp_done = bytes.len() - 1;
            let neither = bytes.len();
            bytes[jnp1] = (neither - (jnp1 + 1)) as u8;
            let opc = if op == FloatIntrinsic::Minimum {
                0x5D
            } else {
                0x5F
            };
            bytes.extend_from_slice(&[pfx, 0x0F, opc, 0xC1]); // min/maxss/sd xmm0, xmm1
            let end = bytes.len();
            bytes[jp0] = (end - (jp0 + 1)) as u8;
            bytes[jmp_done] = (end - (jmp_done + 1)) as u8;
        }
        _ => {}
    }
}

pub(super) fn emit_sse_rr(bytes: &mut Vec<u8>, pfx: u8, opcodes: &[u8], reg: u8, rm: u8) {
    if pfx != 0 {
        bytes.push(pfx);
    }
    emit_rex(bytes, false, reg, 0, rm);
    bytes.extend_from_slice(opcodes);
    bytes.push(modrm(3, reg, rm));
}

