use kfrc_body::Simd128Op;

use super::encode_float::*;
use super::encode_gpr::*;
use crate::mir::{MemOp, PReg};

pub(super) fn emit_simd_load_const64_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    dst: u8,
    val: u64,
) {
    emit_mov_r64_imm64(bytes, PReg::R11, val);
    if use_vex_128 {
        emit_vex_rr(bytes, 1, 1, 1, 0, 0x6E, dst, 0, PReg::R11 as u8);
        emit_vex_rr(bytes, 1, 1, 0, 0, 0x6C, dst, dst, dst);
    } else {
        emit_mov_xmm_from_gpr(bytes, dst, PReg::R11, false);
        emit_punpcklqdq(bytes, dst, dst);
    }
}

/// Binary integer opcodes. The legacy 0F, 0F 38 and 0F 3A maps use
/// the same numbers in VEX and EVEX. Restrict the shared table to the
/// widths the lowering and allocator support.
fn packed_binary(op: Simd128Op, width: u16) -> (u8, u8, Option<u8>) {
    use Simd128Op::*;
    match op {
        BitAnd => (1, 0xDB, None),
        BitOr => (1, 0xEB, None),
        BitXor => (1, 0xEF, None),
        Add8 if width <= 256 => (1, 0xFC, None),
        Add16 if width <= 256 => (1, 0xFD, None),
        Add32 => (1, 0xFE, None),
        Add64 => (1, 0xD4, None),
        Sub8 if width <= 256 => (1, 0xF8, None),
        Sub16 if width <= 256 => (1, 0xF9, None),
        Sub32 => (1, 0xFA, None),
        Sub64 => (1, 0xFB, None),
        MulLo16 if width <= 256 => (1, 0xD5, None),
        MulHiU16 if width <= 256 => (1, 0xE4, None),
        SatSubU8 if width <= 256 => (1, 0xD8, None),
        SatSubU16 if width <= 256 => (1, 0xD9, None),
        SatSubS8 if width <= 256 => (1, 0xE8, None),
        SatSubS16 if width <= 256 => (1, 0xE9, None),
        CmpEq8 if width <= 256 => (1, 0x74, None),
        CmpEq16 if width <= 256 => (1, 0x75, None),
        CmpEq32 if width <= 256 => (1, 0x76, None),
        CmpGtS8 if width <= 256 => (1, 0x64, None),
        CmpGtS16 if width <= 256 => (1, 0x65, None),
        CmpGtS32 if width <= 256 => (1, 0x66, None),
        MinU8 if width <= 256 => (1, 0xDA, None),
        MaxU8 if width <= 256 => (1, 0xDE, None),
        Pshufb if width <= 256 => (2, 0x00, None),
        PsadBw if width == 128 => (1, 0xF6, None),
        PmaddUbSw if width == 128 => (2, 0x04, None),
        PmaddWd if width == 128 => (1, 0xF5, None),
        Shl32 if width == 128 => (1, 0xF2, None),
        AesEnc if width == 128 => (2, 0xDC, None),
        AesEncLast if width == 128 => (2, 0xDD, None),
        AesDec if width == 128 => (2, 0xDE, None),
        AesDecLast if width == 128 => (2, 0xDF, None),
        PackSsDw if width == 128 => (1, 0x6B, None),
        PackSsWb if width == 128 => (1, 0x63, None),
        PackUsWb if width == 128 => (1, 0x67, None),
        PackUsDw if width == 128 => (2, 0x2B, None),
        UnpackLo8 if width <= 256 => (1, 0x60, None),
        UnpackLo16 if width <= 256 => (1, 0x61, None),
        UnpackHi8 if width <= 256 => (1, 0x68, None),
        UnpackHi16 if width <= 256 => (1, 0x69, None),
        PunpcklQdq if width <= 256 => (1, 0x6C, None),
        PunpckhQdq if width <= 256 => (1, 0x6D, None),
        CmpEq64 if width == 256 => (2, 0x29, None),
        MinS8 if width == 256 => (2, 0x38, None),
        MaxS8 if width == 256 => (2, 0x3C, None),
        PermD if width == 256 => (2, 0x36, None),
        Pclmul00 => (3, 0x44, Some(0x00)),
        Pclmul01 => (3, 0x44, Some(0x01)),
        Pclmul10 => (3, 0x44, Some(0x10)),
        Pclmul11 => (3, 0x44, Some(0x11)),
        Palignr(n) if width <= 256 => (3, 0x0F, Some(n)),
        Perm2x128(n) if width == 256 => (3, 0x46, Some(n)),
        Sha1NextE if width == 128 => (2, 0xC8, None),
        Sha1Msg1 if width == 128 => (2, 0xC9, None),
        Sha1Msg2 if width == 128 => (2, 0xCA, None),
        Sha256Rnds2 if width == 128 => (2, 0xCB, None),
        Sha256Msg1 if width == 128 => (2, 0xCC, None),
        Sha256Msg2 if width == 128 => (2, 0xCD, None),
        Sha1Rnds4(n) if width == 128 => (3, 0xCC, Some(n)),
        _ => panic!("illegal {width}-bit SIMD op reached x86-64 encoder: {op:?}"),
    }
}

fn packed_shift(op: Simd128Op) -> Option<(u8, u8, u8)> {
    use Simd128Op::*;
    Some(match op {
        ShrU16Imm(n) => (0x71, 2, n),
        Shl16Imm(n) => (0x71, 6, n),
        ShrU32Imm(n) => (0x72, 2, n),
        Shl32Imm(n) => (0x72, 6, n),
        ShrU64Imm(n) => (0x73, 2, n),
        Shl64Imm(n) => (0x73, 6, n),
        Psrldq(n) => (0x73, 3, n),
        Pslldq(n) => (0x73, 7, n),
        _ => return None,
    })
}

fn emit_legacy(bytes: &mut Vec<u8>, prefix: u8, map: u8, opcode: u8, dst: u8, src: u8) {
    match map {
        1 => emit_sse_rr(bytes, prefix, &[0x0F, opcode], dst, src),
        2 => emit_sse_rr(bytes, prefix, &[0x0F, 0x38, opcode], dst, src),
        3 => emit_sse_rr(bytes, prefix, &[0x0F, 0x3A, opcode], dst, src),
        _ => unreachable!(),
    }
}

fn reversed_cmp_opcode(op: Simd128Op) -> u8 {
    use Simd128Op::*;
    match op {
        CmpLtS8 => 0x64,
        CmpLtS16 => 0x65,
        CmpLtS32 => 0x66,
        _ => unreachable!(),
    }
}

/// Zero-implicit-XMM-clobber 128-bit SIMD encoder (supports legacy SSE2..SSE4.2/AES/PCLMUL/SHA-NI
/// and AVX 128-bit VEX when `use_vex_128` is set; 7 SHA-NI instructions always stay legacy!).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_simd128_xmm(
    bytes: &mut Vec<u8>,
    use_vex_128: bool,
    op: Simd128Op,
    dst: u8,
    lhs: u8,
    rhs: u8,
    bitmask_dst: Option<PReg>,
    tmp1: Option<u8>,
    tmp2: Option<u8>,
) {
    use Simd128Op::*;
    // Binary legacy SSE and SHA-NI overwrite lhs. SHA-NI has no VEX
    // form even when the move feeding it uses VEX.
    let binary = |bytes: &mut Vec<u8>, map, opcode| {
        let sha = kfrc_cfg_ir::target_features::is_sha_ni_op(op);
        if use_vex_128 && !sha {
            emit_vex_rr(bytes, map, 1, 0, 0, opcode, dst, lhs, rhs);
        } else {
            let src = if dst == rhs && crate::mir::simd_commutes(op, false) {
                lhs
            } else {
                debug_assert!(dst == lhs || dst != rhs, "destructive {op:?} aliases rhs");
                emit_movdqa_rr(bytes, use_vex_128, dst, lhs);
                rhs
            };
            emit_legacy(bytes, if sha { 0 } else { 0x66 }, map, opcode, dst, src);
        }
    };
    let unary = |bytes: &mut Vec<u8>, map, opcode, dst, src| {
        if use_vex_128 {
            emit_vex_rr(bytes, map, 1, 0, 0, opcode, dst, 0, src);
        } else {
            emit_legacy(bytes, 0x66, map, opcode, dst, src);
        }
    };
    if let Some((opcode, group, imm)) = packed_shift(op) {
        // VEX puts dst in vvvv because ModRM.reg selects the shift.
        if use_vex_128 {
            emit_vex_rr(bytes, 1, 1, 0, 0, opcode, group, dst, lhs);
        } else {
            emit_movdqa_rr(bytes, false, dst, lhs);
            emit_sse_rr(bytes, 0x66, &[0x0F, opcode], group, dst);
        }
        bytes.push(imm);
        return;
    }
    match op {
        CmpEq64 => {
            // SSE2 compares dwords. AND each result with its neighbour.
            let t = tmp1.expect("CmpEq64 requires tmp1");
            binary(bytes, 1, 0x76);
            unary(bytes, 1, 0x70, t, dst);
            bytes.push(0xB1);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xDB, dst, dst, t);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xDB], dst, t);
            }
        }
        CmpLtS8 | CmpLtS16 | CmpLtS32 => {
            let opcode = reversed_cmp_opcode(op);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, opcode, dst, rhs, lhs);
            } else {
                let t = tmp1.expect("signed less-than requires tmp1");
                emit_movdqa_rr(bytes, false, t, rhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, opcode], t, lhs);
                emit_movdqa_rr(bytes, false, dst, t);
            }
        }
        CmpGtU8 | CmpLtU8 | CmpGtU16 | CmpLtU16 | CmpGtU32 | CmpLtU32 | MinS8 | MaxS8 => {
            // Bias both operands by the sign bit to exchange signed and
            // unsigned order. Only min/max need the bias removed afterwards.
            let t = tmp1.expect("biased comparison requires tmp1");
            let bias = tmp2.expect("biased comparison requires tmp2");
            let byte_sign = 0x8080_8080_8080_8080;
            let (mask, opcode) = match op {
                CmpGtU16 | CmpLtU16 => (0x8000_8000_8000_8000, 0x65),
                CmpGtU32 | CmpLtU32 => (0x8000_0000_8000_0000, 0x66),
                MinS8 => (byte_sign, 0xDA),
                MaxS8 => (byte_sign, 0xDE),
                _ => (byte_sign, 0x64),
            };
            emit_simd_load_const64_xmm(bytes, use_vex_128, bias, mask);
            let (a, b) = if matches!(op, CmpLtU8 | CmpLtU16 | CmpLtU32) {
                (t, dst)
            } else {
                (dst, t)
            };
            let unbias = matches!(op, MinS8 | MaxS8);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, t, rhs, bias);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, dst, lhs, bias);
                emit_vex_rr(bytes, 1, 1, 0, 0, opcode, dst, a, b);
                if unbias {
                    emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, dst, dst, bias);
                }
            } else {
                emit_movdqa_rr(bytes, false, t, rhs);
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, bias);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], t, bias);
                emit_sse_rr(bytes, 0x66, &[0x0F, opcode], a, b);
                emit_movdqa_rr(bytes, false, dst, a);
                if unbias {
                    emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, bias);
                }
            }
        }
        Bitmask8 | Bitmask16 | Bitmask32 | Bitmask64 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            let src = if op == Bitmask16 {
                let t = tmp1.expect("Bitmask16 requires tmp1");
                if use_vex_128 {
                    emit_vex_rr(bytes, 1, 1, 0, 0, 0x71, 4, t, lhs);
                    bytes.push(15);
                    emit_vex_rr(bytes, 1, 1, 0, 0, 0x63, t, t, t);
                } else {
                    emit_movdqa_rr(bytes, false, t, lhs);
                    emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 4, t);
                    bytes.push(15);
                    emit_sse_rr(bytes, 0x66, &[0x0F, 0x63], t, t);
                }
                t
            } else {
                lhs
            };
            if op == Bitmask32 {
                if use_vex_128 {
                    emit_vex_rr(bytes, 1, 0, 0, 0, 0x50, d as u8, 0, src);
                } else {
                    emit_sse_rr(bytes, 0, &[0x0F, 0x50], d as u8, src);
                }
            } else {
                unary(
                    bytes,
                    1,
                    if op == Bitmask64 { 0x50 } else { 0xD7 },
                    d as u8,
                    src,
                );
            }
            if op == Bitmask16 {
                emit_alu_ri_w(bytes, false, 4, d, 0xFF);
            }
        }
        Splat8 | Splat16 | Splat32 | Splat64 | Pshufd(_) => {
            let mut src = lhs;
            let mut unpack = |opcode| {
                if use_vex_128 {
                    emit_vex_rr(bytes, 1, 1, 0, 0, opcode, dst, src, src);
                } else {
                    emit_movdqa_rr(bytes, false, dst, src);
                    emit_sse_rr(bytes, 0x66, &[0x0F, opcode], dst, dst);
                }
                src = dst;
            };
            if op == Splat64 {
                unpack(0x6C);
                return;
            }
            if op == Splat8 {
                unpack(0x60);
            }
            if matches!(op, Splat8 | Splat16) {
                unpack(0x61);
            }
            unary(bytes, 1, 0x70, dst, src);
            bytes.push(if let Pshufd(n) = op { n } else { 0 });
        }
        AesImc => unary(bytes, 2, 0xDB, dst, lhs),
        AesKeygenAssist(imm) => {
            unary(bytes, 3, 0xDF, dst, lhs);
            bytes.push(imm);
        }
        VcvtPh2Ps => emit_vex_rr(bytes, 2, 1, 0, 0, 0x13, dst, 0, lhs),
        VcvtPs2Ph(imm) => {
            // VCVTPS2PH puts the destination in ModRM.rm.
            emit_vex_rr(bytes, 3, 1, 0, 0, 0x1D, lhs, 0, dst);
            bytes.push(imm);
        }
        _ => {
            let (map, opcode, imm) = packed_binary(op, 128);
            binary(bytes, map, opcode);
            if let Some(n) = imm {
                bytes.push(n);
            }
        }
    }
}

// VEX2 implies 0F, W=0 and no X/B extension. The register encoded
// in ModRM.reg can still use its high bit; so can the vvvv operand.
fn emit_vex_prefix(bytes: &mut Vec<u8>, map: u8, rxb: u8, wvlp: u8) {
    if map == 1 && rxb & 0x60 == 0x60 && wvlp & 0x80 == 0 {
        bytes.extend_from_slice(&[0xC5, (rxb & 0x80) | wvlp]);
    } else {
        bytes.extend_from_slice(&[0xC4, rxb | (map & 0x1F), wvlp]);
    }
}

/// Emit VEX prefix + opcode + ModRM for reg-reg AVX/AVX2 instructions (`xmm`/`ymm`).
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
    emit_vex_prefix(
        bytes,
        mmmmm,
        (r << 7) | (x << 6) | (b << 5),
        ((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 0x03),
    );
    bytes.push(opcode);
    bytes.push(modrm(3, reg, rm));
}

/// Emit VEX prefix + opcode + ModRM/SIB/disp for memory AVX/AVX2 instructions.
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
    emit_vex_prefix(
        bytes,
        mmmmm,
        (r << 7) | (x << 6) | (b << 5),
        ((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 0x03),
    );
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

/// Full-width m512 operands with EVEX.b=0 have a 64-byte tuple.
/// Broadcasts and scalar operands would require their own tuple scale.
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
    if mem.disp % 64 == 0 && i8::try_from(mem.disp / 64).is_ok() {
        emit_modrm_mem(bytes, reg, base, idx, mem.disp / 64, false);
    } else {
        emit_modrm_mem(bytes, reg, base, idx, mem.disp, true);
    }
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
    tmp: Option<u8>,
) {
    // Extracting the low lane is a register view. A coalesced view
    // needs no write at all; an explicit widening still clears the high bits.
    if op == Simd128Op::Extract128(0) && !kfrc_cfg_ir::PassEnv::get().is_disabled("simd_lane_view")
    {
        emit_movdqa_rr(bytes, true, dst, lhs);
        return;
    }
    use Simd128Op::*;
    if !is_512 && let Some((opcode, group, imm)) = packed_shift(op) {
        emit_vex_rr(bytes, 1, 1, 0, 1, opcode, group, dst, lhs);
        bytes.push(imm);
        return;
    }
    match op {
        ZeroExt128To256 => {
            // An actual 128-bit VEX write is required even for dst == lhs.
            emit_vex_rr(bytes, 1, 1, 0, 0, 0x6F, dst, 0, lhs);
        }
        Broadcast128 => {
            if is_512 {
                emit_evex512_rr(bytes, 3, 1, 1, 0x43, dst, lhs, lhs); // vshufi64x2
            } else {
                emit_vex_rr(bytes, 3, 1, 0, 1, 0x46, dst, lhs, lhs); // vperm2i128
            }
            bytes.push(0);
        }
        Extract128(imm) => {
            if is_512 {
                emit_evex512_rr(bytes, 3, 1, 0, 0x39, lhs, 0, dst);
            } else {
                emit_vex_rr(bytes, 3, 1, 0, 1, 0x39, lhs, 0, dst);
            }
            bytes.push(imm & if is_512 { 3 } else { 1 });
        }
        Insert128(imm) if !is_512 => {
            emit_vex_rr(bytes, 3, 1, 0, 1, 0x38, dst, lhs, rhs);
            bytes.push(imm & 1);
        }
        Pshufd(imm) if !is_512 => {
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x70, dst, 0, lhs);
            bytes.push(imm);
        }
        Bitmask8 if !is_512 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax) as u8;
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xD7, d, 0, lhs);
        }
        CmpLtS8 | CmpLtS16 | CmpLtS32 if !is_512 => {
            assert!(rhs_mem.is_none(), "{op:?} requires a register rhs");
            emit_vex_rr(bytes, 1, 1, 0, 1, reversed_cmp_opcode(op), dst, rhs, lhs);
        }
        CmpGtU8 | CmpLtU8 if !is_512 => {
            // a > b iff max(a, b) != b. Only the second input may be memory.
            let (a, b) = if op == CmpLtU8 {
                assert!(rhs_mem.is_none(), "CmpLtU8 requires a register rhs");
                (rhs, lhs)
            } else {
                (lhs, rhs)
            };
            let t = tmp.expect("unsigned byte comparison requires EarlyDef tmp");
            debug_assert!(t != dst && t != a && (rhs_mem.is_some() || t != b));
            for (opcode, src) in [(0xDE, a), (0x74, t)] {
                if let Some(mem) = rhs_mem {
                    emit_vex_mem(bytes, 1, 1, 0, 1, opcode, t, src, mem);
                } else {
                    emit_vex_rr(bytes, 1, 1, 0, 1, opcode, t, src, b);
                }
            }
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, t);
        }
        _ => {
            let (map, opcode, imm) = packed_binary(op, if is_512 { 512 } else { 256 });
            let w = u8::from(matches!(op, BitAnd | BitOr | BitXor | Add64 | Sub64));
            match (is_512, rhs_mem) {
                (true, Some(m)) => emit_evex512_mem(bytes, map, 1, w, opcode, dst, lhs, m),
                (true, None) => emit_evex512_rr(bytes, map, 1, w, opcode, dst, lhs, rhs),
                (false, Some(m)) => emit_vex_mem(bytes, map, 1, 0, 1, opcode, dst, lhs, m),
                (false, None) => emit_vex_rr(bytes, map, 1, 0, 1, opcode, dst, lhs, rhs),
            }
            if let Some(n) = imm {
                bytes.push(n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::Reg;

    #[test]
    fn evex_full_vector_displacements_round_trip_in_bytes() {
        for base in [PReg::Rcx, PReg::Rsp, PReg::Rbp, PReg::R13] {
            for offset in [-8256, -8192, -128, -64, -1, 0, 1, 64, 127, 192, 8128, 8192] {
                let mem = MemOp::base_disp(Reg::Phys(base), offset);
                let mut bytes = Vec::new();
                emit_evex512_mem(&mut bytes, 3, 1, 1, 0x25, 3, 5, mem);
                let mode = bytes[5] >> 6;
                let disp = &bytes[6 + usize::from(base == PReg::Rsp)..];
                let decoded = match mode {
                    0 => {
                        assert!(!matches!(base, PReg::Rbp | PReg::R13) && disp.is_empty());
                        0
                    }
                    1 => {
                        assert_eq!(disp.len(), 1);
                        64 * i32::from(disp[0] as i8)
                    }
                    2 => i32::from_le_bytes(disp.try_into().unwrap()),
                    _ => panic!("register operand"),
                };
                assert_eq!(decoded, offset);
                assert_eq!(
                    mode == 2,
                    offset % 64 != 0 || !(-8192..=8128).contains(&offset)
                );
            }
        }
    }

    #[test]
    fn vex2_keeps_extended_dest_and_source_but_never_drops_x_b_w_or_map() {
        let mut bytes = Vec::new();
        emit_vex_rr(&mut bytes, 1, 1, 0, 1, 0xef, 8, 9, 2);
        assert_eq!(bytes, [0xc5, 0x35, 0xef, 0xc2]); // vpxor ymm8, ymm9, ymm2
        for (map, w, rm) in [(1, 0, 10), (2, 0, 2), (1, 1, 2)] {
            bytes.clear();
            emit_vex_rr(&mut bytes, map, 1, w, 1, 0xef, 8, 9, rm);
            assert_eq!(bytes[0], 0xc4);
        }
        let mut mem = MemOp::base_disp(Reg::Phys(PReg::Rax), 0);
        mem.index = Some((Reg::Phys(PReg::R10), 4));
        bytes.clear();
        emit_vex_mem(&mut bytes, 1, 1, 0, 1, 0xef, 8, 9, mem);
        assert_eq!(bytes, [0xc4, 0x21, 0x35, 0xef, 0x04, 0x90]);
    }
}
