fn check(a: &[u8], b: &[u8], width: usize) {
    let mut result = [0xa5; 226];
    let dst = result[1..].as_mut_ptr();
    unsafe {
        if width == 16 {
            packed::packed_sse2(a.as_ptr(), b.as_ptr(), dst);
        } else {
            packed::packed_avx2(a.as_ptr(), b.as_ptr(), dst);
        }
    }
    let mut expected = [0xa5; 226];
    let e = &mut expected[1..];
    for i in 0..width {
        e[2 * width + i] = a[i].saturating_sub(b[i]);
        e[3 * width + i] = (a[i] as i8).saturating_sub(b[i] as i8) as u8;
    }
    for i in (0..width).step_by(2) {
        let x = u16::from_le_bytes([a[i], a[i + 1]]);
        let y = u16::from_le_bytes([b[i], b[i + 1]]);
        let product = u32::from(x) * u32::from(y);
        let lanes = [
            (0, product as u16),
            (1, (product >> 16) as u16),
            (4, x.saturating_sub(y)),
            (5, (x as i16).saturating_sub(y as i16) as u16),
        ];
        for (index, value) in lanes {
            let pos = index * width + i;
            e[pos..pos + 2].copy_from_slice(&value.to_le_bytes());
        }
    }
    if width == 32 {
        for i in (0..32).step_by(4) {
            let j = usize::from(b[i] & 7) * 4;
            e[192 + i..196 + i].copy_from_slice(&a[j..j + 4]);
        }
    }
    assert_eq!(result, expected);
}

fn check_views(src: &[u8], width: usize) {
    let mut out = [0xa5; 134];
    let mut expected = out;
    let dst = out[1..].as_mut_ptr();
    unsafe {
        if width == 64 {
            packed::views_512(src.as_ptr(), dst);
        } else {
            packed::views_256(src.as_ptr(), dst);
        }
    }
    for i in 0..width / 16 {
        expected[1 + i * 17..17 + i * 17].copy_from_slice(&src[i * 16..(i + 1) * 16]);
    }
    expected[69..69 + width].copy_from_slice(&src[..width]);
    assert_eq!(out, expected);
}

fn main() {
    let avx512f = std::is_x86_feature_detected!("avx512f");
    let avx2 = std::is_x86_feature_detected!("avx2");
    let mut seed = 0xcafe1234u32;
    let special = [0, 1, 127, 128, 254, 255];
    for i in 0..4096 {
        let mut input = [0u8; 65];
        for v in &mut input {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = (seed >> 24) as u8;
        }
        if i < 36 {
            input[1..33].fill(special[i / 6]);
            input[33..].fill(special[i % 6]);
        }
        let (a, b) = input[1..].split_at(32);
        check(a, b, 16);
        if avx2 {
            check(a, b, 32);
            check_views(&input[1..], 32);
        }
        if avx512f {
            check_views(&input[1..], 64);
        }
    }
    println!("4096 cases: SSE2, AVX2={avx2}, AVX512F={avx512f}");
}
