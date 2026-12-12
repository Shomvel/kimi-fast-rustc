// Compile once per backend and compare the full output including the boundary rows.
use std::hint::black_box;

#[inline(never)]
fn words(a: u64, b: u64, hi: u64, signed: i64) -> [u64; 5] {
    let x = (u128::from(hi) << 64) | u128::from(a);
    let p = x.wrapping_mul(u128::from(b));
    let q = (i128::from(signed)).wrapping_mul(i128::from(b));
    [
        (p >> 64) as u64,
        b.wrapping_mul(a),
        (q >> 64) as u64,
        b.wrapping_mul(signed as u64),
        u64::from((x as i128) < 0),
    ]
}
#[inline(never)]
fn guard<const LO: u128, const HI: u128>(x: u128) -> u8 {
    u8::from(LO <= HI && x >= LO && x <= HI)
        | (u8::from(
            (LO as i128) <= (HI as i128)
                && (x as i128) >= (LO as i128)
                && (x as i128) <= (HI as i128),
        ) << 1)
}

// Check the reciprocal quotient and the remainder reconstructed from it
// against division by an opaque runtime value. Hit both sides of exact
// multiples, including the last multiple representable at each width.
macro_rules! check_division {
    ($name:ident, $ty:ty) => {
        #[inline(never)]
        fn $name<const D: $ty>(x: $ty) {
            let d = black_box(D);
            let multiple = <$ty>::MAX / D * D;
            for n in [0, D - 1, D, D + 1, multiple - 1, multiple, multiple + 1, <$ty>::MAX, x] {
                let n = black_box(n);
                assert!(n / D == n / d && n % D == n % d);
            }
        }
    };
}
check_division!(check_u32, u32);
check_division!(check_u64, u64);

#[inline(never)]
fn guarded(x: u64, fallback: u64) -> (u64, u64, u64) {
    let bounded = if x < 10000 { x } else { 37 };
    let mixed = if x < 10000 { x } else { fallback };
    let prior = bounded.wrapping_sub(1);
    let q = if bounded >= 1970 {
        prior.wrapping_sub(1900) / 100
    } else {
        prior / 100
    };
    (q, bounded % 400, mixed / 100)
}

#[inline(never)]
fn walk(x: &mut u64, mask: u64) -> u64 {
    let mut count = 0u64;
    while *x != 0 {
        if *x & mask != 0 {
            *x >>= 1;
        } else {
            *x -= 1;
        }
        count += 1;
    }
    count
}

fn main() {
    let edges = [0, 1, u64::MAX, 1 << 63, (1 << 63) - 1, 1 << 32];
    let mut state = 1u64;
    let mut digest = 0u64;
    for j in 0..100_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        if j < 10002 {
            let x = j as u64;
            let n = if x < 10000 { x } else { 37 };
            let base = if n >= 1970 { 1901 } else { 1 };
            let mixed = if x < 10000 { x } else { state };
            let (q, r, other) = guarded(black_box(x), black_box(state));
            assert!(q == n.wrapping_sub(base) / black_box(100));
            assert!(r == n % black_box(400) && other == mixed / black_box(100));
        }
        if j < 4096 {
            let mut cursor = black_box(state);
            let steps = walk(&mut cursor, 0x8000_0000_0000_00ff);
            let mut expected = state;
            for _ in 0..steps {
                assert!(expected != 0);
                expected = if expected >> 63 != 0 || expected as u8 != 0 {
                    expected / 2
                } else {
                    expected - 1
                };
            }
            assert!(cursor == 0 && expected == 0);
            check_u32::<14>(state as u32);
            check_u32::<38>(state as u32);
            check_u32::<{ 7 << 28 }>(state as u32);
            check_u64::<42>(state);
            check_u64::<100>(state);
            check_u64::<400>(state);
            check_u64::<{ 7 << 59 }>(state);
        }
        let a = if j < 216 { edges[j % 6] } else { state };
        let b = if j < 216 {
            edges[(j / 6) % 6]
        } else {
            state.rotate_right(23)
        };
        let high = if j < 216 {
            edges[(j / 36) % 6]
        } else {
            state.reverse_bits()
        };
        let x = (u128::from(high) << 64) | u128::from(a);
        let values = words(
            black_box(a),
            black_box(b),
            black_box(high),
            black_box(high as i64),
        );
        let flags = [
            guard::<0, { u128::MAX }>(x),
            guard::<{ 1 << 127 }, { (1 << 127) - 1 }>(x),
            guard::<{ 1 << 64 }, { u64::MAX as u128 }>(x),
            guard::<1, 1>(x),
        ];
        if j < 216 {
            println!("{values:x?} {flags:?}");
        }
        for n in values.into_iter().chain(flags.map(u64::from)) {
            digest = digest.rotate_left(11) ^ n;
        }
    }
    println!("{digest:016x}");
}
