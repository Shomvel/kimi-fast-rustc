//! Value semantics shared by the IR and machine interpreters. Each
//! interpreter decides which operations it accepts and where results go.

use kfrc_body::Simd128Op::{self, *};

/// Pack the sign bit of each little-endian element, lowest lane first.
pub fn bitmask(input: &[u8], element: usize) -> u64 {
    input.chunks_exact(element).enumerate().fold(0, |bits, (i, lane)| bits | (u64::from(lane[element - 1] >> 7) << i))
}

pub(super) fn splat(a: &[u8], bits: u8, out: &mut [u8]) {
    let size = usize::from(bits / 8);
    for lane in out.chunks_exact_mut(size) {
        lane.copy_from_slice(&a[..size]);
    }
}

/// Evaluate an operation on equal-width byte slices. Returns false when
/// the operation requires a different operand or result layout.
pub fn apply(op: Simd128Op, a: &[u8], b: &[u8], out: &mut [u8]) -> bool {
    debug_assert_eq!(a.len(), out.len());
    debug_assert_eq!(b.len(), out.len());
    if let Some(bits) = op.splat_bits() {
        splat(a, bits, out);
        return true;
    }
    fn mask(yes: bool) -> u64 {
        0u64.wrapping_sub(u64::from(yes))
    }
    let mut lane_op = |size: usize, f: fn(u64, u64) -> u64| {
        let read = |bytes: &[u8]| {
            let mut low = [0; 8];
            low[..size].copy_from_slice(bytes);
            u64::from_le_bytes(low)
        };
        for ((dst, x), y) in out.chunks_exact_mut(size).zip(a.chunks_exact(size)).zip(b.chunks_exact(size)) {
            let res = f(read(x), read(y));
            dst.copy_from_slice(&res.to_le_bytes()[..size]);
        }
    };
    match op {
        BitAnd => lane_op(1, |x, y| x & y),
        BitOr => lane_op(1, |x, y| x | y),
        BitXor => lane_op(1, |x, y| x ^ y),
        Add8 => lane_op(1, u64::wrapping_add),
        Add16 => lane_op(2, u64::wrapping_add),
        Add32 => lane_op(4, u64::wrapping_add),
        Add64 => lane_op(8, u64::wrapping_add),
        Sub8 => lane_op(1, u64::wrapping_sub),
        Sub16 => lane_op(2, u64::wrapping_sub),
        Sub32 => lane_op(4, u64::wrapping_sub),
        Sub64 => lane_op(8, u64::wrapping_sub),
        MulLo16 => lane_op(2, u64::wrapping_mul),
        MulHiU16 => lane_op(2, |x, y| (x * y) >> 16),
        PmaddUbSw => lane_op(2, |x, y| {
            let lo = i32::from(x as u8) * i32::from(y as i8);
            let hi = i32::from((x >> 8) as u8) * i32::from((y >> 8) as i8);
            (lo + hi).clamp(i16::MIN.into(), i16::MAX.into()) as u16 as u64
        }),
        PmaddWd => lane_op(4, |x, y| {
            let lo = i32::from(x as i16) * i32::from(y as i16);
            let hi = i32::from((x >> 16) as i16) * i32::from((y >> 16) as i16);
            u64::from(lo.wrapping_add(hi) as u32)
        }),
        SatSubU8 => lane_op(1, u64::saturating_sub),
        SatSubU16 => lane_op(2, u64::saturating_sub),
        SatSubS8 => lane_op(1, |x, y| (x as i8).saturating_sub(y as i8) as u64),
        SatSubS16 => lane_op(2, |x, y| (x as i16).saturating_sub(y as i16) as u64),
        CmpEq8 => lane_op(1, |x, y| mask(x == y)),
        CmpEq16 => lane_op(2, |x, y| mask(x == y)),
        CmpEq32 => lane_op(4, |x, y| mask(x == y)),
        CmpEq64 => lane_op(8, |x, y| mask(x == y)),
        CmpGtS8 => lane_op(1, |x, y| mask((x as i8) > (y as i8))),
        CmpGtS16 => lane_op(2, |x, y| mask((x as i16) > (y as i16))),
        CmpGtS32 => lane_op(4, |x, y| mask((x as i32) > (y as i32))),
        CmpLtS8 => lane_op(1, |x, y| mask((x as i8) < (y as i8))),
        CmpLtS16 => lane_op(2, |x, y| mask((x as i16) < (y as i16))),
        CmpLtS32 => lane_op(4, |x, y| mask((x as i32) < (y as i32))),
        CmpGtU8 => lane_op(1, |x, y| mask(x > y)),
        CmpGtU16 => lane_op(2, |x, y| mask(x > y)),
        CmpGtU32 => lane_op(4, |x, y| mask(x > y)),
        CmpLtU8 => lane_op(1, |x, y| mask(x < y)),
        CmpLtU16 => lane_op(2, |x, y| mask(x < y)),
        CmpLtU32 => lane_op(4, |x, y| mask(x < y)),
        MinU8 => lane_op(1, |x, y| (x as u8).min(y as u8) as u64),
        MaxU8 => lane_op(1, |x, y| (x as u8).max(y as u8) as u64),
        MinS8 => lane_op(1, |x, y| ((x as i8).min(y as i8) as u8) as u64),
        MaxS8 => lane_op(1, |x, y| ((x as i8).max(y as i8) as u8) as u64),
        PermD if out.len() == 32 => {
            for (i, dst) in out.chunks_exact_mut(4).enumerate() {
                let src = usize::from(a[i * 4] & 7) * 4;
                dst.copy_from_slice(&b[src..src + 4]);
            }
        }
        Perm2x128(imm) if out.len() == 32 => {
            for (dst, sel) in out.chunks_exact_mut(16).zip([imm, imm >> 4]) {
                if sel & 8 != 0 {
                    dst.fill(0);
                } else {
                    let src = if sel & 2 == 0 { a } else { b };
                    let start = usize::from(sel & 1) * 16;
                    dst.copy_from_slice(&src[start..start + 16]);
                }
            }
        }
        PsadBw => {
            for (i, dst) in out.chunks_exact_mut(8).enumerate() {
                let sum: u64 = (8 * i..8 * i + 8).map(|j| u64::from(a[j].abs_diff(b[j]))).sum();
                dst.copy_from_slice(&sum.to_le_bytes());
            }
        }
        ShrU16Imm(n) | Shl16Imm(n) | ShrU32Imm(n) | Shl32Imm(n) | ShrU64Imm(n) | Shl64Imm(n) => {
            let size = match op {
                ShrU16Imm(_) | Shl16Imm(_) => 2,
                ShrU32Imm(_) | Shl32Imm(_) => 4,
                _ => 8,
            };
            let left = matches!(op, Shl16Imm(_) | Shl32Imm(_) | Shl64Imm(_));
            for (dst, src) in out.chunks_exact_mut(size).zip(a.chunks_exact(size)) {
                let mut bytes = [0; 8];
                bytes[..size].copy_from_slice(src);
                let v = u64::from_le_bytes(bytes);
                let shifted = if left { v.checked_shl(n.into()) } else { v.checked_shr(n.into()) };
                dst.copy_from_slice(&shifted.unwrap_or(0).to_le_bytes()[..size]);
            }
        }
        Pshufb | Palignr(_) | Pshufd(_) | Pslldq(_) | Psrldq(_) | UnpackLo8 | UnpackHi8 | UnpackLo16 | UnpackHi16
        | PunpcklQdq | PunpckhQdq => {
            for ((dst, x), y) in out.chunks_exact_mut(16).zip(a.chunks_exact(16)).zip(b.chunks_exact(16)) {
                shuffle(op, x, y, dst);
            }
        }
        _ => return false,
    }
    true
}

// These operations never cross a 128-bit boundary, even in wide vectors.
fn shuffle(op: Simd128Op, a: &[u8], b: &[u8], dst: &mut [u8]) {
    match op {
        Pshufb => {
            for (d, &ctl) in dst.iter_mut().zip(b) {
                *d = if ctl & 0x80 == 0 { a[usize::from(ctl & 15)] } else { 0 };
            }
        }
        Palignr(imm) => {
            let mut pair = [0; 32];
            pair[..16].copy_from_slice(b);
            pair[16..].copy_from_slice(a);
            for (i, d) in dst.iter_mut().enumerate() {
                *d = pair.get(usize::from(imm) + i).copied().unwrap_or(0);
            }
        }
        Pshufd(imm) => {
            for (i, d) in dst.chunks_exact_mut(4).enumerate() {
                let src = usize::from((imm >> (i * 2)) & 3) * 4;
                d.copy_from_slice(&a[src..src + 4]);
            }
        }
        Pslldq(n) | Psrldq(n) => {
            let shift = usize::from(n.min(16));
            dst.fill(0);
            if matches!(op, Pslldq(_)) {
                dst[shift..].copy_from_slice(&a[..16 - shift]);
            } else {
                dst[..16 - shift].copy_from_slice(&a[shift..]);
            }
        }
        _ => {
            let size = match op {
                UnpackLo8 | UnpackHi8 => 1,
                UnpackLo16 | UnpackHi16 => 2,
                PunpcklQdq | PunpckhQdq => 8,
                _ => unreachable!(),
            };
            let high = matches!(op, UnpackHi8 | UnpackHi16 | PunpckhQdq);
            let base = if high { 8 } else { 0 };
            for (i, pair) in dst.chunks_exact_mut(2 * size).enumerate() {
                let src = base + i * size;
                pair[..size].copy_from_slice(&a[src..src + size]);
                pair[size..].copy_from_slice(&b[src..src + size]);
            }
        }
    }
}

#[test]
fn lane_boundaries_and_signs() {
    let data = std::array::from_fn::<_, 64, _>(|i| (i as u8) | 0x80);
    let mut out = [0xff; 64];
    for op in [
        Shl16Imm(16),
        ShrU32Imm(32),
        Shl64Imm(64),
        Psrldq(16),
        Pslldq(255),
    ] {
        out.fill(0xff);
        assert!(apply(op, &data, &data, &mut out));
        assert_eq!(out, [0; 64], "{op:?}");
    }
    assert!(apply(Palignr(15), &data, &[0x11; 64], &mut out));
    for i in (0..64).step_by(16) {
        assert_eq!(out[i], 0x11);
        assert_eq!(out[i + 1..i + 16], data[i..i + 15]);
    }
    assert_eq!(bitmask(&data, 1), u64::MAX);
    assert_eq!(bitmask(&[128, 127, 0, 128, 128, 1], 2), 2);
    assert!(apply(CmpLtS8, &data, &[0; 64], &mut out));
    assert_eq!(out, [0xff; 64]);
    assert!(apply(CmpLtU8, &data, &[0; 64], &mut out));
    assert_eq!(out, [0; 64]);
}
