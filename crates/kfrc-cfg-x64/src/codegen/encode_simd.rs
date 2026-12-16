use kfrc_body::Simd128Op;

use crate::mir::{MemOp, PReg};
use super::encode_float::*;
use super::encode_gpr::*;

pub(super) fn emit_simd_load_const64_xmm(bytes: &mut Vec<u8>, use_vex_128: bool, dst: u8, val: u64) {
    emit_mov_r64_imm64(bytes, PReg::R11, val);
    if use_vex_128 {
        emit_vex_rr(bytes, 1, 1, 1, 0, 0x6E, dst, 0, PReg::R11 as u8);
        emit_vex_rr(bytes, 1, 1, 0, 0, 0x6C, dst, dst, dst);
    } else {
        emit_mov_xmm_from_gpr(bytes, dst, PReg::R11, false);
        emit_punpcklqdq(bytes, dst, dst);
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
    // Helper: emit 2-address legacy SSE2 or 3-address VEX 128-bit binary op.
    let emit_bin = |bytes: &mut Vec<u8>, mmmmm: u8, pp: u8, legacy_pfx: u8, legacy_opc: &[u8], vex_opc: u8, comm: bool| {
        if use_vex_128 {
            emit_vex_rr(bytes, mmmmm, pp, 0, 0, vex_opc, dst, lhs, rhs);
        } else if dst == lhs {
            emit_sse_rr(bytes, legacy_pfx, legacy_opc, dst, rhs);
        } else if comm && dst == rhs {
            emit_sse_rr(bytes, legacy_pfx, legacy_opc, dst, lhs);
        } else {
            debug_assert!(
                dst != rhs,
                "non-commutative legacy SSE2 {op:?} must have EarlyDef preventing dst == rhs"
            );
            emit_movdqa_rr(bytes, false, dst, lhs);
            emit_sse_rr(bytes, legacy_pfx, legacy_opc, dst, rhs);
        }
    };
    let emit_bin_imm = |bytes: &mut Vec<u8>, mmmmm: u8, pp: u8, legacy_pfx: u8, legacy_opc: &[u8], vex_opc: u8, imm: u8| {
        if use_vex_128 {
            emit_vex_rr(bytes, mmmmm, pp, 0, 0, vex_opc, dst, lhs, rhs);
            bytes.push(imm);
        } else {
            if dst != lhs {
                debug_assert!(dst != rhs, "legacy {op:?} must not alias dst == rhs");
                emit_movdqa_rr(bytes, false, dst, lhs);
            }
            emit_sse_rr(bytes, legacy_pfx, legacy_opc, dst, rhs);
            bytes.push(imm);
        }
    };
    let emit_sha_bin = |bytes: &mut Vec<u8>, opc: &[u8]| {
        // SHA-NI instructions have NO VEX form; always legacy `0F 38`/`0F 3A`.
        if dst != lhs {
            debug_assert!(dst != rhs, "SHA-NI {op:?} must have EarlyDef preventing dst == rhs");
            emit_movdqa_rr(bytes, use_vex_128, dst, lhs);
        }
        emit_sse_rr(bytes, 0, opc, dst, rhs);
    };

    match op {
        Simd128Op::BitAnd => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xDB], 0xDB, true),
        Simd128Op::BitOr => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xEB], 0xEB, true),
        Simd128Op::BitXor => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xEF], 0xEF, true),
        Simd128Op::Add8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xFC], 0xFC, true),
        Simd128Op::Add16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xFD], 0xFD, true),
        Simd128Op::Add32 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xFE], 0xFE, true),
        Simd128Op::Add64 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xD4], 0xD4, true),
        Simd128Op::Sub8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xF8], 0xF8, false),
        Simd128Op::Sub16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xF9], 0xF9, false),
        Simd128Op::Sub32 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xFA], 0xFA, false),
        Simd128Op::Sub64 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xFB], 0xFB, false),
        Simd128Op::MulLo16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xD5], 0xD5, true),
        Simd128Op::MulHiU16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xE4], 0xE4, true),
        Simd128Op::SatSubU8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xD8], 0xD8, false),
        Simd128Op::SatSubU16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xD9], 0xD9, false),
        Simd128Op::SatSubS8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xE8], 0xE8, false),
        Simd128Op::SatSubS16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xE9], 0xE9, false),
        Simd128Op::CmpEq8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x74], 0x74, true),
        Simd128Op::CmpEq16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x75], 0x75, true),
        Simd128Op::CmpEq32 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x76], 0x76, true),
        Simd128Op::CmpEq64 => {
            let t1 = tmp1.expect("Simd128 CmpEq64 requires tmp1");
            emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x76], 0x76, true); // pcmpeqd dst, lhs, rhs
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x70, t1, 0, dst);
                bytes.push(0xB1);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xDB, dst, dst, t1);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], t1, dst); // pshufd t1, dst, 0xB1
                bytes.push(0xB1);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xDB], dst, t1); // pand dst, t1
            }
        }
        Simd128Op::CmpGtS8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x64], 0x64, false),
        Simd128Op::CmpGtS16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x65], 0x65, false),
        Simd128Op::CmpGtS32 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x66], 0x66, false),
        Simd128Op::CmpLtS8 | Simd128Op::CmpLtS16 | Simd128Op::CmpLtS32 => {
            let opc = match op {
                Simd128Op::CmpLtS8 => 0x64,
                Simd128Op::CmpLtS16 => 0x65,
                _ => 0x66,
            };
            if use_vex_128 {
                // `lhs < rhs` == `rhs > lhs`
                emit_vex_rr(bytes, 1, 1, 0, 0, opc, dst, rhs, lhs);
            } else {
                let t1 = tmp1.expect("Simd128 CmpLtS requires tmp1");
                emit_movdqa_rr(bytes, false, t1, rhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, opc], t1, lhs);
                emit_movdqa_rr(bytes, false, dst, t1);
            }
        }
        Simd128Op::CmpGtU8
        | Simd128Op::CmpGtU16
        | Simd128Op::CmpGtU32
        | Simd128Op::CmpLtU8
        | Simd128Op::CmpLtU16
        | Simd128Op::CmpLtU32 => {
            let t1 = tmp1.expect("Simd128 unsigned cmp requires tmp1");
            let t2 = tmp2.expect("Simd128 unsigned cmp requires tmp2");
            let (mask, opc, is_lt) = match op {
                Simd128Op::CmpGtU8 => (0x8080_8080_8080_8080u64, 0x64u8, false),
                Simd128Op::CmpGtU16 => (0x8000_8000_8000_8000u64, 0x65u8, false),
                Simd128Op::CmpGtU32 => (0x8000_0000_8000_0000u64, 0x66u8, false),
                Simd128Op::CmpLtU8 => (0x8080_8080_8080_8080u64, 0x64u8, true),
                Simd128Op::CmpLtU16 => (0x8000_8000_8000_8000u64, 0x65u8, true),
                _ => (0x8000_0000_8000_0000u64, 0x66u8, true),
            };
            emit_simd_load_const64_xmm(bytes, use_vex_128, t2, mask);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, t1, rhs, t2); // vpxor t1, rhs, mask
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, dst, lhs, t2); // vpxor dst, lhs, mask
                if is_lt {
                    emit_vex_rr(bytes, 1, 1, 0, 0, opc, dst, t1, dst);
                } else {
                    emit_vex_rr(bytes, 1, 1, 0, 0, opc, dst, dst, t1);
                }
            } else {
                emit_movdqa_rr(bytes, false, t1, rhs);
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, t2);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], t1, t2);
                if is_lt {
                    emit_sse_rr(bytes, 0x66, &[0x0F, opc], t1, dst);
                    emit_movdqa_rr(bytes, false, dst, t1);
                } else {
                    emit_sse_rr(bytes, 0x66, &[0x0F, opc], dst, t1);
                }
            }
        }
        Simd128Op::MinU8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xDA], 0xDA, true),
        Simd128Op::MaxU8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xDE], 0xDE, true),
        Simd128Op::MinS8 | Simd128Op::MaxS8 => {
            let t1 = tmp1.expect("Simd128 MinS8/MaxS8 requires tmp1");
            let t2 = tmp2.expect("Simd128 MinS8/MaxS8 requires tmp2");
            let opc = if op == Simd128Op::MinS8 { 0xDA } else { 0xDE };
            emit_simd_load_const64_xmm(bytes, use_vex_128, t2, 0x8080_8080_8080_8080u64);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, t1, rhs, t2);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, dst, lhs, t2);
                emit_vex_rr(bytes, 1, 1, 0, 0, opc, dst, dst, t1);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xEF, dst, dst, t2);
            } else {
                emit_movdqa_rr(bytes, false, t1, rhs);
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, t2);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], t1, t2);
                emit_sse_rr(bytes, 0x66, &[0x0F, opc], dst, t1);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, t2);
            }
        }
        Simd128Op::Bitmask8 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xD7, d as u8, 0, lhs);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xD7], d as u8, lhs);
            }
        }
        Simd128Op::Bitmask16 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            let t1 = tmp1.expect("Simd128 Bitmask16 requires tmp1");
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x71, 4, t1, lhs); // vpsraw t1, lhs, 15
                bytes.push(0x0F);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x63, t1, t1, t1); // vpacksswb t1, t1, t1
                emit_vex_rr(bytes, 1, 1, 0, 0, 0xD7, d as u8, 0, t1); // vpmovmskb d, t1
            } else {
                emit_movdqa_rr(bytes, false, t1, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 4, t1); // psraw t1, 15
                bytes.push(0x0F);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x63], t1, t1); // packsswb t1, t1
                emit_sse_rr(bytes, 0x66, &[0x0F, 0xD7], d as u8, t1); // pmovmskb d, t1
            }
            emit_alu_ri_w(bytes, false, 4, d, 0xFF);
        }
        Simd128Op::Bitmask32 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 0, 0, 0, 0x50, d as u8, 0, lhs);
            } else {
                emit_sse_rr(bytes, 0, &[0x0F, 0x50], d as u8, lhs);
            }
        }
        Simd128Op::Bitmask64 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x50, d as u8, 0, lhs);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x50], d as u8, lhs);
            }
        }
        Simd128Op::Pshufb => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0x00], 0x00, false),
        Simd128Op::Pclmul00 => emit_bin_imm(bytes, 3, 1, 0x66, &[0x0F, 0x3A, 0x44], 0x44, 0x00),
        Simd128Op::Pclmul01 => emit_bin_imm(bytes, 3, 1, 0x66, &[0x0F, 0x3A, 0x44], 0x44, 0x01),
        Simd128Op::Pclmul10 => emit_bin_imm(bytes, 3, 1, 0x66, &[0x0F, 0x3A, 0x44], 0x44, 0x10),
        Simd128Op::Pclmul11 => emit_bin_imm(bytes, 3, 1, 0x66, &[0x0F, 0x3A, 0x44], 0x44, 0x11),
        Simd128Op::PsadBw => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xF6], 0xF6, true),
        Simd128Op::PmaddUbSw => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0x04], 0x04, false),
        Simd128Op::PmaddWd => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xF5], 0xF5, true),
        Simd128Op::Shl32 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0xF2], 0xF2, false),
        Simd128Op::Splat8 => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x60, dst, lhs, lhs);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x61, dst, dst, dst);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x70, dst, 0, dst);
                bytes.push(0x00);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x60], dst, dst);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x61], dst, dst);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst);
                bytes.push(0x00);
            }
        }
        Simd128Op::Splat16 => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x61, dst, lhs, lhs);
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x70, dst, 0, dst);
                bytes.push(0x00);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x61], dst, dst);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst);
                bytes.push(0x00);
            }
        }
        Simd128Op::Splat32 => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x70, dst, 0, lhs);
                bytes.push(0x00);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, lhs);
                bytes.push(0x00);
            }
        }
        Simd128Op::Splat64 => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x6C, dst, lhs, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6C], dst, dst);
            }
        }
        Simd128Op::Palignr(imm) => emit_bin_imm(bytes, 3, 1, 0x66, &[0x0F, 0x3A, 0x0F], 0x0F, imm),
        Simd128Op::ShrU16Imm(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x71, 2, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 2, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::Shl16Imm(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x71, 6, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 6, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::ShrU32Imm(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x72, 2, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x72], 2, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::Shl32Imm(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x72, 6, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x72], 6, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::ShrU64Imm(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x73, 2, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x73], 2, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::Shl64Imm(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x73, 6, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x73], 6, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::Sha1NextE => emit_sha_bin(bytes, &[0x0F, 0x38, 0xC8]),
        Simd128Op::Sha1Msg1 => emit_sha_bin(bytes, &[0x0F, 0x38, 0xC9]),
        Simd128Op::Sha1Msg2 => emit_sha_bin(bytes, &[0x0F, 0x38, 0xCA]),
        Simd128Op::Sha1Rnds4(imm) => {
            emit_sha_bin(bytes, &[0x0F, 0x3A, 0xCC]);
            bytes.push(imm);
        }
        Simd128Op::Sha256Rnds2 => emit_sha_bin(bytes, &[0x0F, 0x38, 0xCB]),
        Simd128Op::Sha256Msg1 => emit_sha_bin(bytes, &[0x0F, 0x38, 0xCC]),
        Simd128Op::Sha256Msg2 => emit_sha_bin(bytes, &[0x0F, 0x38, 0xCD]),
        Simd128Op::AesImc => {
            if use_vex_128 {
                emit_vex_rr(bytes, 2, 1, 0, 0, 0xDB, dst, 0, lhs);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0xDB], dst, lhs);
            }
        }
        Simd128Op::AesEnc => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0xDC], 0xDC, false),
        Simd128Op::AesEncLast => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0xDD], 0xDD, false),
        Simd128Op::AesDec => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0xDE], 0xDE, false),
        Simd128Op::AesDecLast => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0xDF], 0xDF, false),
        Simd128Op::AesKeygenAssist(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 3, 1, 0, 0, 0xDF, dst, 0, lhs);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0xDF], dst, lhs);
            }
            bytes.push(imm);
        }
        Simd128Op::VcvtPh2Ps => {
            emit_vex_rr(bytes, 2, 1, 0, 0, 0x13, dst, 0, lhs);
        }
        Simd128Op::VcvtPs2Ph(imm) => {
            // VEX.128.66.0F3A.W0 1D /r ib: VCVTPS2PH xmm_dst(rm), xmm_src(reg), imm8
            emit_vex_rr(bytes, 3, 1, 0, 0, 0x1D, lhs, 0, dst);
            bytes.push(imm);
        }
        Simd128Op::PackSsDw => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x6B], 0x6B, false),
        Simd128Op::PackSsWb => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x63], 0x63, false),
        Simd128Op::PackUsWb => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x67], 0x67, false),
        Simd128Op::PackUsDw => emit_bin(bytes, 2, 1, 0x66, &[0x0F, 0x38, 0x2B], 0x2B, false),
        Simd128Op::Pshufd(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x70, dst, 0, lhs);
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, lhs);
            }
            bytes.push(imm);
        }
        Simd128Op::Pslldq(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x73, 7, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x73], 7, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::Psrldq(imm) => {
            if use_vex_128 {
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x73, 3, dst, lhs);
            } else {
                emit_movdqa_rr(bytes, false, dst, lhs);
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x73], 3, dst);
            }
            bytes.push(imm);
        }
        Simd128Op::UnpackLo8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x60], 0x60, false),
        Simd128Op::UnpackLo16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x61], 0x61, false),
        Simd128Op::UnpackHi8 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x68], 0x68, false),
        Simd128Op::UnpackHi16 => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x69], 0x69, false),
        Simd128Op::PunpcklQdq => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x6C], 0x6C, false),
        Simd128Op::PunpckhQdq => emit_bin(bytes, 1, 1, 0x66, &[0x0F, 0x6D], 0x6D, false),
        Simd128Op::ScalarToVecZero | Simd128Op::ExtractLane0 => {
            unreachable!("{op:?} is lowered during isel")
        }
        Simd128Op::PermD
        | Simd128Op::Perm2x128(_)
        | Simd128Op::Insert128(_)
        | Simd128Op::Extract128(_)
        | Simd128Op::ZeroExt128To256
        | Simd128Op::Broadcast128 => {
            unreachable!("{op:?} is only valid for 256/512-bit SimdWide")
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
            Simd128Op::ZeroExt128To256 => {
                // VEX.128.66.0F.WIG 6F /r: VMOVDQA xmm_dst, xmm_lhs (zeroes bits [511:128] of zmm_dst)
                emit_vex_rr(bytes, 1, 1, 0, 0, 0x6F, dst, 0, lhs);
            }
            Simd128Op::Broadcast128 => {
                // EVEX.512.66.0F3A.W1 43 /r 00: VSHUFI64X2 zmm_dst, zmm_lhs, zmm_lhs, $0x00
                // Broadcasts lhs[127:0] into all four 128-bit lanes of zmm_dst (baseline AVX-512F, reg-reg).
                emit_evex512_rr(bytes, 3, 1, 1, 0x43, dst, lhs, lhs);
                bytes.push(0x00);
            }
            Simd128Op::Extract128(imm) => {
                // EVEX.512.66.0F3A.W0 39 /r ib: VEXTRACTI32X4 xmm_dst(rm), zmm_lhs(reg), imm8 (AVX-512F)
                emit_evex512_rr(bytes, 3, 1, 0, 0x39, lhs, 0, dst);
                bytes.push(imm & 3);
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
        Simd128Op::MulLo16 => emit_256(1, 1, 0, 1, 0xD5),
        Simd128Op::MulHiU16 => emit_256(1, 1, 0, 1, 0xE4),
        Simd128Op::PsadBw => emit_256(1, 1, 0, 1, 0xF6),
        Simd128Op::PmaddUbSw => emit_256(2, 1, 0, 1, 0x04),
        Simd128Op::PmaddWd => emit_256(1, 1, 0, 1, 0xF5),
        Simd128Op::SatSubU8 => emit_256(1, 1, 0, 1, 0xD8),
        Simd128Op::SatSubU16 => emit_256(1, 1, 0, 1, 0xD9),
        Simd128Op::SatSubS8 => emit_256(1, 1, 0, 1, 0xE8),
        Simd128Op::SatSubS16 => emit_256(1, 1, 0, 1, 0xE9),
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
            // Pure-VEX unsigned `lhs > rhs`: `!(max_u8(lhs, rhs) == rhs)` using explicit EarlyDef `tmp`.
            let t = tmp.expect("CmpGtU8 requires explicit EarlyDef tmp register");
            debug_assert!(t != dst && t != lhs && (rhs_mem.is_some() || t != rhs));
            if let Some(mem) = rhs_mem {
                emit_vex_mem(bytes, 1, 1, 0, 1, 0xDE, t, lhs, mem);
                emit_vex_mem(bytes, 1, 1, 0, 1, 0x74, t, t, mem);
            } else {
                emit_vex_rr(bytes, 1, 1, 0, 1, 0xDE, t, lhs, rhs);
                emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, t, t, rhs);
            }
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, t);
        }
        Simd128Op::CmpLtU8 => {
            assert!(
                rhs_mem.is_none(),
                "CmpLtU8 cannot fuse rhs_mem directly into vpmaxub(rhs, lhs)"
            );
            // Pure-VEX unsigned `lhs < rhs`: `!(max_u8(rhs, lhs) == lhs)` using explicit EarlyDef `tmp`.
            let t = tmp.expect("CmpLtU8 requires explicit EarlyDef tmp register");
            debug_assert!(t != lhs && t != rhs && t != dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xDE, t, rhs, lhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, t, t, lhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, t);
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
        Simd128Op::PermD => emit_256(2, 1, 0, 1, 0x36),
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
        Simd128Op::Shl32Imm(imm) => {
            // VEX.256.66.0F.WIG 72 /6 ib: VPSLLD dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x72, 6, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU64Imm(imm) => {
            // VEX.256.66.0F.WIG 73 /2 ib: VPSRLQ dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x73, 2, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::Shl64Imm(imm) => {
            // VEX.256.66.0F.WIG 73 /6 ib: VPSLLQ dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x73, 6, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::ZeroExt128To256 => {
            // VEX.128.66.0F.WIG 6F /r: VMOVDQA xmm_dst, xmm_lhs (zeroes upper 128 bits of ymm_dst)
            emit_vex_rr(bytes, 1, 1, 0, 0, 0x6F, dst, 0, lhs);
        }
        Simd128Op::Broadcast128 => {
            // VEX.256.66.0F3A.W0 46 /r 00: VPERM2I128 ymm_dst, ymm_lhs, ymm_lhs, $0x00
            emit_vex_rr(bytes, 3, 1, 0, 1, 0x46, dst, lhs, lhs);
            bytes.push(0x00);
        }
        Simd128Op::Extract128(imm) => {
            // VEX.256.66.0F3A.W0 39 /r ib: VEXTRACTI128 xmm_dst(rm), ymm_lhs(reg), imm8
            emit_vex_rr(bytes, 3, 1, 0, 1, 0x39, lhs, 0, dst);
            bytes.push(imm & 1);
        }
        Simd128Op::Insert128(imm) => {
            // VEX.256.66.0F3A.W0 38 /r ib: VINSERTI128 ymm_dst(reg), ymm_lhs(vvvv), xmm_rhs(rm), imm8
            emit_vex_rr(bytes, 3, 1, 0, 1, 0x38, dst, lhs, rhs);
            bytes.push(imm & 1);
        }
        Simd128Op::Pshufd(imm) => {
            // VEX.256.66.0F.WIG 70 /r ib: VPSHUFD dst, lhs, imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x70, dst, 0, lhs);
            bytes.push(imm);
        }
        Simd128Op::Pslldq(imm) => {
            // VEX.256.66.0F.WIG 73 /7 ib: VPSLLDQ dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x73, 7, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::Psrldq(imm) => {
            // VEX.256.66.0F.WIG 73 /3 ib: VPSRLDQ dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x73, 3, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::UnpackLo8 => emit_256(1, 1, 0, 1, 0x60),
        Simd128Op::UnpackLo16 => emit_256(1, 1, 0, 1, 0x61),
        Simd128Op::UnpackHi8 => emit_256(1, 1, 0, 1, 0x68),
        Simd128Op::UnpackHi16 => emit_256(1, 1, 0, 1, 0x69),
        Simd128Op::PunpcklQdq => emit_256(1, 1, 0, 1, 0x6C),
        Simd128Op::PunpckhQdq => emit_256(1, 1, 0, 1, 0x6D),
        _ => panic!("illegal 256-bit SimdWide op reached x86-64 encoder: {op:?}"),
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
                assert_eq!(mode == 2, offset % 64 != 0 || !(-8192..=8128).contains(&offset));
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
