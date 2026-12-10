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

fn main() {
    let edges = [0, 1, u64::MAX, 1 << 63, (1 << 63) - 1, 1 << 32];
    let mut state = 1u64;
    let mut digest = 0u64;
    for j in 0..100_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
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
