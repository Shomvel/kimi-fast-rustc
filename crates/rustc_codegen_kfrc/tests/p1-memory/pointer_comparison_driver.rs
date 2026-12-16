//! Pointer order is checked using indices and lengths in the LLVM driver.

fn relation(left: (usize, usize), right: (usize, usize)) -> u8 {
    (left == right) as u8
        | (((left != right) as u8) << 1)
        | (((left < right) as u8) << 2)
        | (((left <= right) as u8) << 3)
        | (((left > right) as u8) << 4)
        | (((left >= right) as u8) << 5)
}

pub fn run() {
    for index in 0..8 {
        for other in 0..8 {
            let expected = relation((index, 0), (other, 0));
            assert_eq!(
                memory::pointer_comparisons::thin(index, other),
                (expected, expected, expected, expected, true, true),
            );
        }
    }
    for left_index in 0..3 {
        for right_index in 0..3 {
            for left_len in 0..4 {
                for right_len in 0..4 {
                    let expected = relation((left_index, left_len), (right_index, right_len));
                    assert_eq!(
                        memory::pointer_comparisons::wide(
                            left_index,
                            left_len,
                            right_index,
                            right_len
                        ),
                        (expected, expected, true),
                    );
                }
            }
        }
    }
    // Metadata is a full unsigned word even for null data addresses.
    let words = [0, 1, isize::MAX as usize, 1 << (usize::BITS - 1), usize::MAX];
    let keys: Vec<_> = words.into_iter().flat_map(|p| words.map(|n| (p, n))).collect();
    let raw = |(p, n)| std::ptr::slice_from_raw_parts(std::ptr::without_provenance::<u8>(p), n);
    for &a in &keys {
        for &b in &keys {
            assert_eq!(
                memory::pointer_comparisons::raw_slice_order(raw(a), raw(b)),
                (relation(a, b), a.cmp(&b) as i8),
                "{a:?} vs {b:?}"
            );
        }
    }
    println!("pointer-comparisons 64 thin, 144 constructed and 625 raw wide pairs verified");
}
