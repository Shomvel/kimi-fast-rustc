use kfrc_body::{BinaryOp, FloatIntrinsic};

use crate::mir::{CondCode, PReg};
use super::encode_gpr::*;
use super::encode_simd::emit_vex_rr;

pub(super) fn emit_sse_rr(bytes: &mut Vec<u8>, pfx: u8, opcode: &[u8], reg: u8, rm: u8) {
    if pfx != 0 {
        bytes.push(pfx);
    }
    emit_rex(bytes, false, reg, 0, rm);
    bytes.extend_from_slice(opcode);
    bytes.push(modrm(3, reg, rm));
}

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

pub(super) fn emit_movdqa_rr(bytes: &mut Vec<u8>, use_vex_128: bool, dst: u8, src: u8) {
    if dst == src {
        return;
    }
    if use_vex_128 {
        emit_vex_rr(bytes, 1, 1, 0, 0, 0x6F, dst, 0, src);
    } else {
        emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, src);
    }
}

pub(super) fn emit_zero_xmm(bytes: &mut Vec<u8>, use_vex_128: bool, dst: u8) {
    if use_vex_128 {
        emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, dst, dst, dst);
    } else {
        emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, dst);
    }
}

pub(super) fn emit_ucomis(bytes: &mut Vec<u8>, use_vex_128: bool, is_f32: bool, a_xmm: u8, b_xmm: u8) {
    if use_vex_128 {
        let pp = if is_f32 { 0 } else { 1 };
        emit_vex_rr(bytes, 1, pp, 0, 0, 0x2E, a_xmm, 0, b_xmm);
    } else {
        if !is_f32 {
            bytes.push(0x66);
        }
        emit_rex(bytes, false, a_xmm, 0, b_xmm);
        bytes.extend_from_slice(&[0x0F, 0x2E, modrm(3, a_xmm, b_xmm)]);
    }
}

pub(super) fn emit_float_binop_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    op: BinaryOp,
    is_f32: bool,
    dst: u8,
    lhs: u8,
    rhs: u8,
) {
    let opc = match op {
        BinaryOp::Add => 0x58,
        BinaryOp::Sub => 0x5C,
        BinaryOp::Mul => 0x59,
        BinaryOp::Div => 0x5E,
        _ => 0x58,
    };
    if use_vex_128 {
        let pp = if is_f32 { 2 } else { 3 };
        emit_vex_rr(bytes, 1, pp, 0, 0, opc, dst, lhs, rhs);
    } else {
        let pfx = if is_f32 { 0xF3 } else { 0xF2 };
        let comm = matches!(op, BinaryOp::Add | BinaryOp::Mul);
        if dst == lhs {
            emit_sse_rr(bytes, pfx, &[0x0F, opc], dst, rhs);
        } else if comm && dst == rhs {
            emit_sse_rr(bytes, pfx, &[0x0F, opc], dst, lhs);
        } else {
            debug_assert!(
                dst != rhs,
                "non-commutative legacy SSE2 FloatBinOpXmm must have EarlyDef preventing dst == rhs"
            );
            emit_movdqa_rr(bytes, false, dst, lhs);
            emit_sse_rr(bytes, pfx, &[0x0F, opc], dst, rhs);
        }
    }
}

pub(super) fn emit_float_cmp_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    op: BinaryOp,
    is_f32: bool,
    dst: PReg,
    lhs: u8,
    rhs: u8,
) {
    match op {
        BinaryOp::Gt => {
            emit_ucomis(bytes, use_vex_128, is_f32, lhs, rhs);
            emit_setcc_zext(bytes, dst, CondCode::A);
        }
        BinaryOp::Ge => {
            emit_ucomis(bytes, use_vex_128, is_f32, lhs, rhs);
            emit_setcc_zext(bytes, dst, CondCode::Ae);
        }
        BinaryOp::Lt => {
            emit_ucomis(bytes, use_vex_128, is_f32, rhs, lhs);
            emit_setcc_zext(bytes, dst, CondCode::A);
        }
        BinaryOp::Le => {
            emit_ucomis(bytes, use_vex_128, is_f32, rhs, lhs);
            emit_setcc_zext(bytes, dst, CondCode::Ae);
        }
        BinaryOp::Eq => {
            emit_mov_r32_imm32(bytes, dst, 0);
            emit_ucomis(bytes, use_vex_128, is_f32, lhs, rhs);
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
            emit_mov_r32_imm32(bytes, dst, 1);
            emit_ucomis(bytes, use_vex_128, is_f32, lhs, rhs);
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

pub(super) fn emit_float_to_float_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    src_is_f32: bool,
    dst_is_f32: bool,
    dst: u8,
    src: u8,
) {
    if src_is_f32 == dst_is_f32 {
        emit_movdqa_rr(bytes, use_vex_128, dst, src);
    } else if use_vex_128 {
        let pp = if src_is_f32 { 2 } else { 3 }; // F3 = cvtss2sd, F2 = cvtsd2ss
        // Merge upper lanes from `src` (already ready) rather than stale `dst` to avoid false dep.
        emit_vex_rr(bytes, 1, pp, 0, 0, 0x5A, dst, src, src);
    } else {
        let pfx = if src_is_f32 { 0xF3 } else { 0xF2 };
        emit_sse_rr(bytes, pfx, &[0x0F, 0x5A], dst, src);
    }
}

fn emit_cvtsi2sf(bytes: &mut Vec<u8>, use_vex_128: bool, dst_is_f32: bool, dst: u8, src_gpr: PReg) {
    // Break XMM upper-lane false output dependency on stale `dst` (0-cycle rename idiom).
    emit_zero_xmm(bytes, use_vex_128, dst);
    if use_vex_128 {
        let pp = if dst_is_f32 { 2 } else { 3 };
        emit_vex_rr(bytes, 1, pp, 1, 0, 0x2A, dst, dst, src_gpr as u8);
    } else {
        let pfx = if dst_is_f32 { 0xF3 } else { 0xF2 };
        bytes.push(pfx);
        emit_rex(bytes, true, dst, 0, src_gpr as u8);
        bytes.extend_from_slice(&[0x0F, 0x2A, modrm(3, dst, src_gpr as u8)]);
    }
}

fn emit_cvtts2si(bytes: &mut Vec<u8>, use_vex_128: bool, src_is_f32: bool, dst_gpr: PReg, src: u8) {
    if use_vex_128 {
        let pp = if src_is_f32 { 2 } else { 3 };
        emit_vex_rr(bytes, 1, pp, 1, 0, 0x2C, dst_gpr as u8, 0, src);
    } else {
        let pfx = if src_is_f32 { 0xF3 } else { 0xF2 };
        bytes.push(pfx);
        emit_rex(bytes, true, dst_gpr as u8, 0, src);
        bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst_gpr as u8, src)]);
    }
}

/// Zero-implicit-XMM-clobber `Int -> Float` conversion (GPR `src` -> Bank-1 `dst`).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_int_to_float_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    src_bits: u8,
    src_signed: bool,
    dst_is_f32: bool,
    dst: u8,
    src: PReg,
    tmp_gpr: Option<PReg>,
) {
    // Prepare properly sign/zero-extended 64-bit integer in `R11`.
    if src != PReg::R11 {
        emit_mov_rr(bytes, PReg::R11, src);
    }
    if src_bits < 64 {
        if src_signed {
            let shift = 64 - src_bits;
            emit_shift_ri64(bytes, 4, PReg::R11, shift);
            emit_shift_ri64(bytes, 7, PReg::R11, shift);
        } else if src_bits == 32 {
            emit_mov_rr_w(bytes, false, PReg::R11, PReg::R11);
        } else {
            let mask = ((1u64 << src_bits) - 1) as i32;
            emit_alu_ri_w(bytes, false, 4, PReg::R11, mask);
        }
    }
    if src_bits == 64 && !src_signed {
        // Unsigned u64 -> f32/f64 with exact IEEE-754 round-to-nearest-even and ZERO extra XMMs!
        let tmp = tmp_gpr.expect("u64 IntToFloatXmm requires explicit tmp_gpr");
        bytes.extend_from_slice(&[0x4D, 0x85, 0xDB]); // test r11, r11
        bytes.extend_from_slice(&[0x78, 0x00]); // js high
        let js_off = bytes.len() - 1;
        emit_cvtsi2sf(bytes, use_vex_128, dst_is_f32, dst, PReg::R11);
        bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
        let jmp_off = bytes.len() - 1;
        let high_lbl = bytes.len();
        bytes[js_off] = (high_lbl - (js_off + 1)) as u8;
        // high_bit: tmp = r11 & 1; r11 >>= 1; r11 |= tmp; cvtsi2s dst, r11; adds dst, dst
        emit_mov_rr(bytes, tmp, PReg::R11);
        emit_alu_ri_w(bytes, false, 4, tmp, 1); // and tmp32, 1
        emit_shift_ri64(bytes, 5, PReg::R11, 1); // shr r11, 1
        emit_alu_rr_w(bytes, true, 0x09, PReg::R11, tmp); // or r11, tmp
        emit_cvtsi2sf(bytes, use_vex_128, dst_is_f32, dst, PReg::R11);
        emit_float_binop_xmm(bytes, use_vex_128, BinaryOp::Add, dst_is_f32, dst, dst, dst);
        let end = bytes.len();
        bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
    } else {
        emit_cvtsi2sf(bytes, use_vex_128, dst_is_f32, dst, PReg::R11);
    }
}

/// Zero-implicit-XMM-clobber `Float -> Int` conversion (Bank-1 `src` -> GPR `dst`).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_float_to_int_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    src_is_f32: bool,
    dst_bits: u8,
    dst_signed: bool,
    dst: PReg,
    src: u8,
    tmp_xmm1: Option<u8>,
    tmp_xmm2: Option<u8>,
) {
    if dst_bits == 64 && !dst_signed {
        let t1 = tmp_xmm1.expect("u64 FloatToIntXmm requires tmp_xmm1");
        let t2 = tmp_xmm2.expect("u64 FloatToIntXmm requires tmp_xmm2");
        let two_63: u64 = if src_is_f32 {
            0x5F00_0000
        } else {
            0x43E0_0000_0000_0000
        };
        emit_mov_r64_imm64(bytes, PReg::R11, two_63);
        if use_vex_128 {
            emit_vex_rr(bytes, 1, 1, u8::from(!src_is_f32), 0, 0x6E, t1, 0, PReg::R11 as u8);
        } else {
            emit_mov_xmm_from_gpr(bytes, t1, PReg::R11, src_is_f32);
        }
        emit_ucomis(bytes, use_vex_128, src_is_f32, src, t1);
        bytes.extend_from_slice(&[0x73, 0x00]); // jae large
        let jae_off = bytes.len() - 1;
        emit_cvtts2si(bytes, use_vex_128, src_is_f32, dst, src);
        bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
        let jmp_off = bytes.len() - 1;
        let large_lbl = bytes.len();
        bytes[jae_off] = (large_lbl - (jae_off + 1)) as u8;
        // t2 = src - 2^63 (preserves `src` intact!)
        emit_float_binop_xmm(bytes, use_vex_128, BinaryOp::Sub, src_is_f32, t2, src, t1);
        emit_cvtts2si(bytes, use_vex_128, src_is_f32, dst, t2);
        emit_rex(bytes, true, 0, 0, dst as u8);
        bytes.extend_from_slice(&[0x0F, 0xBA, modrm(3, 5, dst as u8), 63]); // btsq $63, dst
        let end = bytes.len();
        bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
    } else {
        emit_cvtts2si(bytes, use_vex_128, src_is_f32, dst, src);
    }
}

/// Zero-implicit-XMM-clobber scalar float intrinsics (`Sqrt`, `MinNum`, `MaxNum`, `Minimum`, `Maximum`).
pub(super) fn emit_float_unary_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    op: FloatIntrinsic,
    is_f32: bool,
    dst: u8,
    lhs: u8,
    rhs: Option<u8>,
) {
    let pfx = if is_f32 { 0xF3 } else { 0xF2 };
    let pp = if is_f32 { 2 } else { 3 };
    match op {
        FloatIntrinsic::Sqrt => {
            if use_vex_128 {
                // Merge upper lanes from `lhs` (already ready) instead of stale `dst`.
                emit_vex_rr(bytes, 1, pp, 0, 0, 0x51, dst, lhs, lhs);
            } else {
                emit_sse_rr(bytes, pfx, &[0x0F, 0x51], dst, lhs);
            }
        }
        FloatIntrinsic::MinNum | FloatIntrinsic::MaxNum => {
            let r = rhs.expect("MinNum/MaxNum requires rhs");
            debug_assert!(
                dst != r || dst == lhs,
                "MinNum/MaxNum must have EarlyDef preventing dst == rhs when dst != lhs"
            );
            emit_movdqa_rr(bytes, use_vex_128, dst, lhs);
            emit_ucomis(bytes, use_vex_128, is_f32, r, r);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp done
            let jp_off = bytes.len() - 1;
            let opc = if op == FloatIntrinsic::MinNum { 0x5D } else { 0x5F };
            if use_vex_128 {
                emit_vex_rr(bytes, 1, pp, 0, 0, opc, dst, dst, r);
            } else {
                emit_sse_rr(bytes, pfx, &[0x0F, opc], dst, r);
            }
            let end = bytes.len();
            bytes[jp_off] = (end - (jp_off + 1)) as u8;
        }
        FloatIntrinsic::Minimum | FloatIntrinsic::Maximum => {
            let r = rhs.expect("Minimum/Maximum requires rhs");
            debug_assert!(
                dst != r || dst == lhs,
                "Minimum/Maximum must have EarlyDef preventing dst == rhs when dst != lhs"
            );
            emit_movdqa_rr(bytes, use_vex_128, dst, lhs);
            emit_ucomis(bytes, use_vex_128, is_f32, dst, dst);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp done (lhs is NaN -> keep dst)
            let jp0 = bytes.len() - 1;
            emit_ucomis(bytes, use_vex_128, is_f32, r, r);
            bytes.extend_from_slice(&[0x7B, 0x00]); // jnp neither_nan
            let jnp1 = bytes.len() - 1;
            emit_movdqa_rr(bytes, use_vex_128, dst, r);
            bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
            let jmp_done = bytes.len() - 1;
            let neither = bytes.len();
            bytes[jnp1] = (neither - (jnp1 + 1)) as u8;
            let opc = if op == FloatIntrinsic::Minimum { 0x5D } else { 0x5F };
            if use_vex_128 {
                emit_vex_rr(bytes, 1, pp, 0, 0, opc, dst, dst, r);
            } else {
                emit_sse_rr(bytes, pfx, &[0x0F, opc], dst, r);
            }
            let end = bytes.len();
            bytes[jp0] = (end - (jp0 + 1)) as u8;
            bytes[jmp_done] = (end - (jmp_done + 1)) as u8;
        }
        _ => {}
    }
}
