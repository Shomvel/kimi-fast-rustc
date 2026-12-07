//! Engine B: Data-Driven Algebraic Simplification Rules (`opt/algebra.rs`).
//!
//! Centralizes sound, bitwidth-exact integer algebraic identities (mirroring the
//! highest-leverage rules of LLVM `InstCombine`) so every tier benefits uniformly
//! without ad-hoc special cases:
//! 1. **Unsigned Division Associativity**:
//!    - `(x / C1) / C2 -> x / (C1 * C2)` when `C1 * C2 <= type_max`
//!    - `(x / C1) / C2 -> 0` when `C1 * C2 > type_max` (since `floor(x / C1) < C2`)
//! 2. **Unsigned Quotient-Comparison Folding**:
//!    - `(x / C) > K -> x >= (K + 1) * C` (or `false` when `(K + 1) * C > type_max`)
//!    - `(x / C) >= K -> x >= K * C` (or `false` when `K * C > type_max`, `true` when `K == 0`)
//!    - `(x / C) < K -> x < K * C` (or `true` when `K * C > type_max`, `false` when `K == 0`)
//!    - `(x / C) <= K -> x <= (K + 1) * C - 1` (or `true` when `(K + 1) * C - 1 >= type_max`)
//! 3. **Unsigned Range-Check Fusion** (ASCII / UTF-8 / parser hot paths):
//!    - `(x >= A) & (x < B)` -> `(x - A) < (B - A)` when `A < B`
//!    - `(x >= A) & (x <= B)` -> `(x - A) <= (B - A)` when `A <= B`

use kfrc_body::BinaryOp;

/// Outcome of a pure algebraic simplification query on a binary operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlgebraRewrite {
    /// Fold the whole expression directly to an integer/bool scalar constant.
    Const(u64),
    /// Replace with `BinOp(op, lhs_from_inner, Const(new_rhs))`.
    BinOpConst {
        op: BinaryOp,
        new_rhs: u64,
    },
    /// Replace `(x >= A) & (x < B)` / `(x >= A) & (x <= B)` with `(x - A) <op> (B - A)`.
    RangeSubCmp {
        sub_const: u64,
        cmp_op: BinaryOp,
        cmp_const: u64,
    },
}

#[inline]
pub fn unsigned_type_max(bits: u32) -> u128 {
    if bits == 0 {
        0
    } else if bits >= 128 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    }
}

/// Simplify unsigned `(x / c1) / c2` (for `bits <= 64`, `c1 >= 1`, `c2 >= 1`).
///
/// Soundness: for all non-negative integers `x`, `floor(floor(x / c1) / c2) == floor(x / (c1 * c2))`.
/// If `c1 * c2 > type_max(bits)`, then `x < c1 * c2` for every representable `x`, so the result is `0`.
pub fn simplify_unsigned_div_div(c1: u64, c2: u64, bits: u32) -> Option<AlgebraRewrite> {
    if c1 == 0 || c2 == 0 || bits == 0 || bits > 64 {
        return None;
    }
    let prod = u128::from(c1) * u128::from(c2);
    let max_val = unsigned_type_max(bits);
    if prod > max_val {
        Some(AlgebraRewrite::Const(0))
    } else {
        Some(AlgebraRewrite::BinOpConst {
            op: BinaryOp::Div,
            new_rhs: prod as u64,
        })
    }
}

/// Simplify unsigned `(x / c) <cmp> k` into a direct comparison on `x` (or a constant bool),
/// eliminating data dependencies on the division latency before conditional branches!
pub fn simplify_unsigned_div_cmp(
    c: u64,
    cmp: BinaryOp,
    k: u64,
    bits: u32,
) -> Option<AlgebraRewrite> {
    if c <= 1 || bits == 0 || bits > 64 {
        return None;
    }
    let max_val = unsigned_type_max(bits);
    let c128 = u128::from(c);
    let k128 = u128::from(k);
    match cmp {
        // `floor(x / c) > k` <=> `x >= (k + 1) * c`
        BinaryOp::Gt => {
            let thresh = (k128 + 1).checked_mul(c128)?;
            if thresh > max_val {
                Some(AlgebraRewrite::Const(0))
            } else {
                Some(AlgebraRewrite::BinOpConst {
                    op: BinaryOp::Ge,
                    new_rhs: thresh as u64,
                })
            }
        }
        // `floor(x / c) >= k` <=> `x >= k * c`
        BinaryOp::Ge => {
            if k == 0 {
                return Some(AlgebraRewrite::Const(1));
            }
            let thresh = k128.checked_mul(c128)?;
            if thresh > max_val {
                Some(AlgebraRewrite::Const(0))
            } else {
                Some(AlgebraRewrite::BinOpConst {
                    op: BinaryOp::Ge,
                    new_rhs: thresh as u64,
                })
            }
        }
        // `floor(x / c) < k` <=> `x < k * c`
        BinaryOp::Lt => {
            if k == 0 {
                return Some(AlgebraRewrite::Const(0));
            }
            let thresh = k128.checked_mul(c128)?;
            if thresh > max_val {
                Some(AlgebraRewrite::Const(1))
            } else {
                Some(AlgebraRewrite::BinOpConst {
                    op: BinaryOp::Lt,
                    new_rhs: thresh as u64,
                })
            }
        }
        // `floor(x / c) <= k` <=> `x <= (k + 1) * c - 1` (or `x < (k + 1) * c`)
        BinaryOp::Le => {
            let thresh = (k128 + 1).checked_mul(c128)?;
            if thresh > max_val {
                Some(AlgebraRewrite::Const(1))
            } else {
                Some(AlgebraRewrite::BinOpConst {
                    op: BinaryOp::Lt,
                    new_rhs: thresh as u64,
                })
            }
        }
        _ => None,
    }
}

/// Fuse unsigned range checks `(x >= lo) & (x < hi)` -> `(x - lo) < (hi - lo)`
/// and `(x >= lo) & (x <= hi)` -> `(x - lo) <= (hi - lo)` (wrapping unsigned subtraction!).
pub fn simplify_unsigned_range_and(
    lo: u64,
    upper_op: BinaryOp,
    hi: u64,
    bits: u32,
) -> Option<AlgebraRewrite> {
    if lo == 0 || bits == 0 || bits > 64 {
        return None;
    }
    let max_val = unsigned_type_max(bits) as u64;
    if lo > max_val || hi > max_val {
        return None;
    }
    match upper_op {
        BinaryOp::Lt => {
            if hi <= lo {
                Some(AlgebraRewrite::Const(0))
            } else {
                Some(AlgebraRewrite::RangeSubCmp {
                    sub_const: lo,
                    cmp_op: BinaryOp::Lt,
                    cmp_const: hi - lo,
                })
            }
        }
        BinaryOp::Le => {
            if hi < lo {
                Some(AlgebraRewrite::Const(0))
            } else {
                Some(AlgebraRewrite::RangeSubCmp {
                    sub_const: lo,
                    cmp_op: BinaryOp::Le,
                    cmp_const: hi - lo,
                })
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhaustive_u8_and_boundary_u64_div_rules() {
        // Exhaustive check over all u8 values for representative (c1, c2) pairs.
        for &(c1, c2) in &[(2u64, 3u64), (10, 10), (16, 16), (17, 17), (1, 255), (255, 2)] {
            let rw = simplify_unsigned_div_div(c1, c2, 8).unwrap();
            for x in 0..=255u64 {
                let expected = (x / c1) / c2;
                let got = match rw {
                    AlgebraRewrite::Const(v) => v,
                    AlgebraRewrite::BinOpConst {
                        op: BinaryOp::Div,
                        new_rhs,
                    } => x / new_rhs,
                    _ => unreachable!(),
                };
                assert_eq!(got, expected, "u8 ({x} / {c1}) / {c2}");
            }
        }
        // Boundary u64 checks including itoa 10^4 chain & overflow to 0.
        assert_eq!(
            simplify_unsigned_div_div(10_000, 10_000, 64),
            Some(AlgebraRewrite::BinOpConst {
                op: BinaryOp::Div,
                new_rhs: 100_000_000
            })
        );
        assert_eq!(
            simplify_unsigned_div_div(10_000_000_000_000_000, 10_000, 64),
            Some(AlgebraRewrite::Const(0))
        );
        // Exhaustive u8 quotient-comparison check across all <, <=, >, >=.
        for c in [2u64, 3, 10, 100, 255] {
            for k in [0u64, 1, 2, 25, 127, 255] {
                for cmp in [BinaryOp::Gt, BinaryOp::Ge, BinaryOp::Lt, BinaryOp::Le] {
                    let rw = simplify_unsigned_div_cmp(c, cmp, k, 8).unwrap();
                    for x in 0..=255u64 {
                        let q = x / c;
                        let expected = match cmp {
                            BinaryOp::Gt => q > k,
                            BinaryOp::Ge => q >= k,
                            BinaryOp::Lt => q < k,
                            BinaryOp::Le => q <= k,
                            _ => unreachable!(),
                        };
                        let got = match rw {
                            AlgebraRewrite::Const(b) => b != 0,
                            AlgebraRewrite::BinOpConst { op, new_rhs } => match op {
                                BinaryOp::Ge => x >= new_rhs,
                                BinaryOp::Lt => x < new_rhs,
                                _ => unreachable!(),
                            },
                            _ => unreachable!(),
                        };
                        assert_eq!(got, expected, "u8 ({x} / {c}) {cmp:?} {k}");
                    }
                }
            }
        }
        // Exhaustive u8 range-check fusion check (`'0'..='9'`, `'a'..='z'`, boundary `255`).
        for &(lo, hi) in &[(b'0' as u64, b'9' as u64), (b'a' as u64, b'z' as u64), (1, 255), (250, 255)] {
            for op in [BinaryOp::Lt, BinaryOp::Le] {
                let rw = simplify_unsigned_range_and(lo, op, hi, 8).unwrap();
                for x in 0..=255u64 {
                    let expected = x >= lo && if op == BinaryOp::Lt { x < hi } else { x <= hi };
                    let got = match rw {
                        AlgebraRewrite::Const(b) => b != 0,
                        AlgebraRewrite::RangeSubCmp {
                            sub_const,
                            cmp_op,
                            cmp_const,
                        } => {
                            let d = (x as u8).wrapping_sub(sub_const as u8) as u64;
                            if cmp_op == BinaryOp::Lt {
                                d < cmp_const
                            } else {
                                d <= cmp_const
                            }
                        }
                        _ => unreachable!(),
                    };
                    assert_eq!(got, expected, "u8 range {x} in [{lo}, {hi}] ({op:?})");
                }
            }
        }
    }
}
