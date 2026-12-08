use kfrc_body::Simd128Op;

use crate::mir::{MemOp, PReg};
use super::encode_float::*;
use super::encode_gpr::*;

pub(super) fn emit_simd_load_const64_xmm2(bytes: &mut Vec<u8>, val: u64) {
    emit_mov_r64_imm64(bytes, PReg::R11, val);
    emit_mov_xmm_from_gpr(bytes, 2, PReg::R11, false);
    emit_punpcklqdq(bytes, 2, 2);
}

pub(super) fn emit_simd128_xmm(
    bytes: &mut Vec<u8>,
    op: Simd128Op,
    dst: u8,
    rhs: u8,
    bitmask_dst: Option<PReg>,
) {
    match op {
        Simd128Op::BitAnd => emit_sse_rr(bytes, 0x66, &[0x0F, 0xDB], dst, rhs),
        Simd128Op::BitOr => emit_sse_rr(bytes, 0x66, &[0x0F, 0xEB], dst, rhs),
        Simd128Op::BitXor => emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, rhs),
        Simd128Op::Add8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFC], dst, rhs),
        Simd128Op::Add16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFD], dst, rhs),
        Simd128Op::Add32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFE], dst, rhs),
        Simd128Op::Add64 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xD4], dst, rhs),
        Simd128Op::Sub8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF8], dst, rhs),
        Simd128Op::Sub16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF9], dst, rhs),
        Simd128Op::Sub32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFA], dst, rhs),
        Simd128Op::Sub64 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFB], dst, rhs),
        Simd128Op::CmpEq8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x74], dst, rhs),
        Simd128Op::CmpEq16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x75], dst, rhs),
        Simd128Op::CmpEq32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x76], dst, rhs),
        Simd128Op::CmpEq64 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x76], dst, rhs); // pcmpeqd dst, rhs
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], 2, dst); // pshufd xmm2, dst, 0xB1
            bytes.push(0xB1);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xDB], dst, 2); // pand dst, xmm2
        }
        Simd128Op::CmpGtS8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x64], dst, rhs),
        Simd128Op::CmpGtS16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x65], dst, rhs),
        Simd128Op::CmpGtS32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x66], dst, rhs),
        Simd128Op::CmpLtS8 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, rhs); // movdqa xmm2, rhs
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x64], 2, dst); // pcmpgtb xmm2, dst
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 2); // movdqa dst, xmm2
        }
        Simd128Op::CmpLtS16 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, rhs);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x65], 2, dst);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 2);
        }
        Simd128Op::CmpLtS32 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, rhs);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x66], 2, dst);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 2);
        }
        Simd128Op::CmpGtU8
        | Simd128Op::CmpGtU16
        | Simd128Op::CmpGtU32
        | Simd128Op::CmpLtU8
        | Simd128Op::CmpLtU16
        | Simd128Op::CmpLtU32 => {
            let (mask, opc, is_lt) = match op {
                Simd128Op::CmpGtU8 => (0x8080_8080_8080_8080u64, 0x64u8, false),
                Simd128Op::CmpGtU16 => (0x8000_8000_8000_8000u64, 0x65u8, false),
                Simd128Op::CmpGtU32 => (0x8000_0000_8000_0000u64, 0x66u8, false),
                Simd128Op::CmpLtU8 => (0x8080_8080_8080_8080u64, 0x64u8, true),
                Simd128Op::CmpLtU16 => (0x8000_8000_8000_8000u64, 0x65u8, true),
                _ => (0x8000_0000_8000_0000u64, 0x66u8, true),
            };
            emit_simd_load_const64_xmm2(bytes, mask);
            if rhs != 1 {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 1, rhs); // movdqa xmm1, rhs
            }
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, 2); // pxor dst, xmm2
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], 1, 2); // pxor xmm1, xmm2
            if is_lt {
                emit_sse_rr(bytes, 0x66, &[0x0F, opc], 1, dst); // pcmpgt xmm1, dst
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 1); // movdqa dst, xmm1
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, opc], dst, 1); // pcmpgt dst, xmm1
            }
        }
        Simd128Op::MinU8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xDA], dst, rhs),
        Simd128Op::MaxU8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xDE], dst, rhs),
        Simd128Op::MinS8 | Simd128Op::MaxS8 => {
            emit_simd_load_const64_xmm2(bytes, 0x8080_8080_8080_8080u64);
            if rhs != 1 {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 1, rhs);
            }
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, 2);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], 1, 2);
            let opc = if op == Simd128Op::MinS8 { 0xDA } else { 0xDE };
            emit_sse_rr(bytes, 0x66, &[0x0F, opc], dst, 1);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, 2);
        }
        Simd128Op::Bitmask8 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xD7], d as u8, dst);
        }
        Simd128Op::Bitmask16 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, dst); // movdqa xmm2, dst
            bytes.extend_from_slice(&[0x66, 0x0F, 0x71, 0xE2, 0x0F]); // psraw xmm2, 15
            bytes.extend_from_slice(&[0x66, 0x0F, 0x63, 0xD2]); // packsswb xmm2, xmm2
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xD7], d as u8, 2); // pmovmskb d, xmm2
            emit_alu_ri_w(bytes, false, 4, d, 0xFF); // and d32, 0xff
        }
        Simd128Op::Bitmask32 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0, &[0x0F, 0x50], d as u8, dst);
        }
        Simd128Op::Bitmask64 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x50], d as u8, dst);
        }
        Simd128Op::Pshufb => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0x00], dst, rhs),
        Simd128Op::Pclmul00 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x00);
        }
        Simd128Op::Pclmul01 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x01);
        }
        Simd128Op::Pclmul10 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x10);
        }
        Simd128Op::Pclmul11 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x11);
        }
        Simd128Op::PsadBw => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF6], dst, rhs),
        Simd128Op::PmaddUbSw => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0x04], dst, rhs),
        Simd128Op::PmaddWd => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF5], dst, rhs),
        Simd128Op::Shl32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF2], dst, rhs),
        Simd128Op::Splat8 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x60], dst, dst); // punpcklbw dst, dst
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x61], dst, dst); // punpcklwd dst, dst
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst); // pshufd dst, dst, 0
            bytes.push(0x00);
        }
        Simd128Op::Splat16 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x61], dst, dst);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst);
            bytes.push(0x00);
        }
        Simd128Op::Splat32 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst);
            bytes.push(0x00);
        }
        Simd128Op::Splat64 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x6C], dst, dst),
        Simd128Op::Palignr(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x0F], dst, rhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU16Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 2, dst);
            bytes.push(imm);
        }
        Simd128Op::Shl16Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 6, dst);
            bytes.push(imm);
        }
        Simd128Op::ShrU32Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x72], 2, dst);
            bytes.push(imm);
        }
        Simd128Op::ShrU64Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x73], 2, dst);
            bytes.push(imm);
        }
        Simd128Op::Sha1NextE => emit_sse_rr(bytes, 0, &[0x0F, 0x38, 0xC8], dst, rhs),
        Simd128Op::Sha1Msg1 => emit_sse_rr(bytes, 0, &[0x0F, 0x38, 0xC9], dst, rhs),
        Simd128Op::Sha1Msg2 => emit_sse_rr(bytes, 0, &[0x0F, 0x38, 0xCA], dst, rhs),
        Simd128Op::Sha1Rnds4(imm) => {
            emit_sse_rr(bytes, 0, &[0x0F, 0x3A, 0xCC], dst, rhs);
            bytes.push(imm);
        }
        Simd128Op::Sha256Rnds2 => emit_sse_rr(bytes, 0, &[0x0F, 0x38, 0xCB], dst, rhs),
        Simd128Op::Sha256Msg1 => emit_sse_rr(bytes, 0, &[0x0F, 0x38, 0xCC], dst, rhs),
        Simd128Op::Sha256Msg2 => emit_sse_rr(bytes, 0, &[0x0F, 0x38, 0xCD], dst, rhs),
        Simd128Op::AesImc => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0xDB], dst, dst),
        Simd128Op::AesEnc => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0xDC], dst, rhs),
        Simd128Op::AesEncLast => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0xDD], dst, rhs),
        Simd128Op::AesDec => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0xDE], dst, rhs),
        Simd128Op::AesDecLast => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0xDF], dst, rhs),
        Simd128Op::AesKeygenAssist(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0xDF], dst, dst);
            bytes.push(imm);
        }
        Simd128Op::VcvtPh2Ps => {
            // VEX.128.66.0F38.W0 13 /r: VCVTPH2PS xmm_dst, xmm_src
            emit_vex_rr(bytes, 2, 1, 0, 0, 0x13, dst, 0, dst);
        }
        Simd128Op::VcvtPs2Ph(imm) => {
            // VEX.128.66.0F3A.W0 1D /r ib: VCVTPS2PH xmm_dst(rm), xmm_src(reg), imm8
            emit_vex_rr(bytes, 3, 1, 0, 0, 0x1D, dst, 0, dst);
            bytes.push(imm);
        }
        Simd128Op::PackSsDw => emit_sse_rr(bytes, 0x66, &[0x0F, 0x6B], dst, rhs),
        Simd128Op::PackSsWb => emit_sse_rr(bytes, 0x66, &[0x0F, 0x63], dst, rhs),
        Simd128Op::PackUsWb => emit_sse_rr(bytes, 0x66, &[0x0F, 0x67], dst, rhs),
        Simd128Op::PackUsDw => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0x2B], dst, rhs),
        Simd128Op::Perm2x128(_) => {
            unreachable!("Perm2x128 is only valid for 256-bit SimdWide")
        }
    }
}

/// Emit 3-byte VEX prefix + opcode + ModRM for reg-reg AVX/AVX2 instructions (`xmm`/`ymm`).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_vex_rr(
    bytes: &mut Vec<u8>,
    mmmmm: u8,
    pp: u8,
    w: u8,
    l: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    rm: u8,
) {
    let r = u8::from(reg < 8);
    let x = 1u8;
    let b = u8::from(rm < 8);
    let vvvv = (!src1) & 0x0F;
    bytes.push(0xC4);
    bytes.push((r << 7) | (x << 6) | (b << 5) | (mmmmm & 0x1F));
    bytes.push(((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 0x03));
    bytes.push(opcode);
    bytes.push(modrm(3, reg, rm));
}

/// Emit 3-byte VEX prefix + opcode + ModRM/SIB/disp for memory AVX/AVX2 instructions.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_vex_mem(
    bytes: &mut Vec<u8>,
    mmmmm: u8,
    pp: u8,
    w: u8,
    l: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    mem: MemOp,
) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let r = u8::from(reg < 8);
    let x = u8::from(idx.is_none_or(|(i, _)| i < 8));
    let b = u8::from(base < 8);
    let vvvv = (!src1) & 0x0F;
    bytes.push(0xC4);
    bytes.push((r << 7) | (x << 6) | (b << 5) | (mmmmm & 0x1F));
    bytes.push(((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 0x03));
    bytes.push(opcode);
    emit_modrm_mem(bytes, reg, base, idx, mem.disp, false);
}

/// Emit 4-byte EVEX prefix + opcode + ModRM for 512-bit reg-reg AVX-512 instructions (`zmm0..15`).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_evex512_rr(
    bytes: &mut Vec<u8>,
    mmm: u8,
    pp: u8,
    w: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    rm: u8,
) {
    let r = u8::from(reg < 8);
    let x = 1u8;
    let b = u8::from(rm < 8);
    let p0 = (r << 7) | (x << 6) | (b << 5) | (1 << 4) | (mmm & 0x07);
    let p1 = ((w & 1) << 7) | (((!src1) & 0x0F) << 3) | (1 << 2) | (pp & 0x03);
    let p2 = 0x48u8; // z=0, L'L=10 (512-bit), b=0, V'=1, aaa=000
    bytes.extend_from_slice(&[0x62, p0, p1, p2, opcode, modrm(3, reg, rm)]);
}

/// Emit 4-byte EVEX prefix + opcode + ModRM/SIB/disp32 for 512-bit memory AVX-512 instructions.
/// Always forces `disp32` (never `disp8`) so EVEX disp8*N scaling never corrupts byte offsets!
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_evex512_mem(
    bytes: &mut Vec<u8>,
    mmm: u8,
    pp: u8,
    w: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    mem: MemOp,
) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let r = u8::from(reg < 8);
    let x = u8::from(idx.is_none_or(|(i, _)| i < 8));
    let b = u8::from(base < 8);
    let p0 = (r << 7) | (x << 6) | (b << 5) | (1 << 4) | (mmm & 0x07);
    let p1 = ((w & 1) << 7) | (((!src1) & 0x0F) << 3) | (1 << 2) | (pp & 0x03);
    let p2 = 0x48u8;
    bytes.extend_from_slice(&[0x62, p0, p1, p2, opcode]);
    emit_modrm_mem(bytes, reg, base, idx, mem.disp, true);
}


#[allow(clippy::too_many_arguments)]
pub(super) fn emit_simd_wide_xmm(
    bytes: &mut Vec<u8>,
    op: Simd128Op,
    dst: u8,
    lhs: u8,
    rhs: u8,
    rhs_mem: Option<MemOp>,
    is_512: bool,
    bitmask_dst: Option<PReg>,
) {
    if is_512 {
        let mut emit_512 = |mmm: u8, pp: u8, w: u8, opcode: u8| {
            if let Some(mem) = rhs_mem {
                emit_evex512_mem(bytes, mmm, pp, w, opcode, dst, lhs, mem);
            } else {
                emit_evex512_rr(bytes, mmm, pp, w, opcode, dst, lhs, rhs);
            }
        };
        match op {
            Simd128Op::BitAnd => emit_512(1, 1, 1, 0xDB),
            Simd128Op::BitOr => emit_512(1, 1, 1, 0xEB),
            Simd128Op::BitXor => emit_512(1, 1, 1, 0xEF),
            Simd128Op::Add32 => emit_512(1, 1, 0, 0xFE),
            Simd128Op::Add64 => emit_512(1, 1, 1, 0xD4),
            Simd128Op::Sub32 => emit_512(1, 1, 0, 0xFA),
            Simd128Op::Sub64 => emit_512(1, 1, 1, 0xFB),
            Simd128Op::Pclmul00 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x00);
            }
            Simd128Op::Pclmul01 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x01);
            }
            Simd128Op::Pclmul10 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x10);
            }
            Simd128Op::Pclmul11 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x11);
            }
            _ => panic!("illegal 512-bit SimdWide op reached x86-64 encoder: {op:?}"),
        }
        return;
    }

    // 256-bit AVX2 (VEX.256 `ymm0..15`):
    let mut emit_256 = |mmmmm: u8, pp: u8, w: u8, l: u8, opcode: u8| {
        if let Some(mem) = rhs_mem {
            emit_vex_mem(bytes, mmmmm, pp, w, l, opcode, dst, lhs, mem);
        } else {
            emit_vex_rr(bytes, mmmmm, pp, w, l, opcode, dst, lhs, rhs);
        }
    };
    match op {
        Simd128Op::BitAnd => emit_256(1, 1, 0, 1, 0xDB),
        Simd128Op::BitOr => emit_256(1, 1, 0, 1, 0xEB),
        Simd128Op::BitXor => emit_256(1, 1, 0, 1, 0xEF),
        Simd128Op::Add8 => emit_256(1, 1, 0, 1, 0xFC),
        Simd128Op::Add16 => emit_256(1, 1, 0, 1, 0xFD),
        Simd128Op::Add32 => emit_256(1, 1, 0, 1, 0xFE),
        Simd128Op::Add64 => emit_256(1, 1, 0, 1, 0xD4),
        Simd128Op::Sub8 => emit_256(1, 1, 0, 1, 0xF8),
        Simd128Op::Sub16 => emit_256(1, 1, 0, 1, 0xF9),
        Simd128Op::Sub32 => emit_256(1, 1, 0, 1, 0xFA),
        Simd128Op::Sub64 => emit_256(1, 1, 0, 1, 0xFB),
        Simd128Op::CmpEq8 => emit_256(1, 1, 0, 1, 0x74),
        Simd128Op::CmpEq16 => emit_256(1, 1, 0, 1, 0x75),
        Simd128Op::CmpEq32 => emit_256(1, 1, 0, 1, 0x76),
        Simd128Op::CmpEq64 => emit_256(2, 1, 0, 1, 0x29),
        Simd128Op::CmpGtS8 => emit_256(1, 1, 0, 1, 0x64),
        Simd128Op::CmpGtS16 => emit_256(1, 1, 0, 1, 0x65),
        Simd128Op::CmpGtS32 => emit_256(1, 1, 0, 1, 0x66),
        Simd128Op::CmpLtS8 => {
            assert!(
                rhs_mem.is_none(),
                "CmpLtS8 cannot fuse rhs_mem directly into vpcmpgtb"
            );
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x64, dst, rhs, lhs);
        }
        Simd128Op::CmpLtS16 => {
            assert!(
                rhs_mem.is_none(),
                "CmpLtS16 cannot fuse rhs_mem directly into vpcmpgtw"
            );
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x65, dst, rhs, lhs);
        }
        Simd128Op::CmpLtS32 => {
            assert!(
                rhs_mem.is_none(),
                "CmpLtS32 cannot fuse rhs_mem directly into vpcmpgtd"
            );
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x66, dst, rhs, lhs);
        }
        Simd128Op::CmpGtU8 => {
            // Pure-VEX unsigned `lhs > rhs`: `!(max_u8(lhs, rhs) == rhs)` using scratch `ymm0`
            // (never aliases `rhs` in `{1, 2..15}` or `dst` in `2..15`!).
            debug_assert!(dst != 0 && (rhs_mem.is_some() || rhs != 0));
            if let Some(mem) = rhs_mem {
                emit_vex_mem(bytes, 1, 1, 0, 1, 0xDE, 0, lhs, mem);
                emit_vex_mem(bytes, 1, 1, 0, 1, 0x74, 0, 0, mem);
            } else {
                emit_vex_rr(bytes, 1, 1, 0, 1, 0xDE, 0, lhs, rhs);
                emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, 0, 0, rhs);
            }
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, 0);
        }
        Simd128Op::CmpLtU8 => {
            assert!(
                rhs_mem.is_none(),
                "CmpLtU8 cannot fuse rhs_mem directly into vpmaxub(rhs, lhs)"
            );
            // Pure-VEX unsigned `lhs < rhs`: `!(max_u8(rhs, lhs) == lhs)` using scratch `ymm1`
            // (never aliases `lhs` in `{0, 2..15}` or `dst` in `2..15`!).
            debug_assert!(lhs != 1 && dst != 1);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xDE, 1, rhs, lhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, 1, 1, lhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, 1);
        }
        Simd128Op::MinU8 => emit_256(1, 1, 0, 1, 0xDA),
        Simd128Op::MaxU8 => emit_256(1, 1, 0, 1, 0xDE),
        Simd128Op::MinS8 => emit_256(2, 1, 0, 1, 0x38),
        Simd128Op::MaxS8 => emit_256(2, 1, 0, 1, 0x3C),
        Simd128Op::Pshufb => emit_256(2, 1, 0, 1, 0x00),
        Simd128Op::Bitmask8 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax) as u8;
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xD7, d, 0, lhs);
        }
        Simd128Op::Pclmul00 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x00);
        }
        Simd128Op::Pclmul01 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x01);
        }
        Simd128Op::Pclmul10 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x10);
        }
        Simd128Op::Pclmul11 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x11);
        }
        Simd128Op::Palignr(imm) => {
            // VEX.256.66.0F3A.WIG 0F /r ib: VPALIGNR dst, lhs(hi), rhs/m256(lo), imm8
            emit_256(3, 1, 0, 1, 0x0F);
            bytes.push(imm);
        }
        Simd128Op::Perm2x128(imm) => {
            // VEX.256.66.0F3A.W0 46 /r ib: VPERM2I128 dst, lhs, rhs/m256, imm8
            emit_256(3, 1, 0, 1, 0x46);
            bytes.push(imm);
        }
        Simd128Op::ShrU16Imm(imm) => {
            // VEX.256.66.0F.WIG 71 /2 ib: VPSRLW dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x71, 2, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::Shl16Imm(imm) => {
            // VEX.256.66.0F.WIG 71 /6 ib: VPSLLW dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x71, 6, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU32Imm(imm) => {
            // VEX.256.66.0F.WIG 72 /2 ib: VPSRLD dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x72, 2, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU64Imm(imm) => {
            // VEX.256.66.0F.WIG 73 /2 ib: VPSRLQ dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x73, 2, dst, lhs);
            bytes.push(imm);
        }
        _ => panic!("illegal 256-bit SimdWide op reached x86-64 encoder: {op:?}"),
    }
}

